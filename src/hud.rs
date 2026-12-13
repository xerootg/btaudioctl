//! The HUD: a click on the tray icon opens a flyout with the headsets, their link
//! statistics and the aptX Adaptive knobs. The look is flat and typographic (Metro)
//! with the lessons of a phone's quick-settings panel: big tiles that carry their own
//! state, nothing hidden behind a hover, and a tap outside (or Escape) dismisses it.
//!
//! Where the compositor speaks the layer-shell protocol (KDE, wlroots) the flyout is a
//! layer surface anchored to the edges of the work area: it sits in the corner the tray
//! lives in, above the panel, like the desktop's own popups; the rest of the surface is
//! clear, and a click there closes it. Elsewhere (X11, GNOME) it is a plain borderless window that
//! closes when it loses focus; `BTAUDIOCTL_HUD=window|layer` forces either.
//!
//! One process does both jobs: an iced *daemon* owns the main thread and the surface,
//! and the tray's [`tray::Engine`] runs behind an async mutex on a tokio runtime of its
//! own, so the menu and the HUD share one picture of the stack and one vendor control
//! session per headset (a second RFCOMM session to the same headset would fail).
//! Every action the HUD takes is a tray [`Msg`], handled by the same code.

use anyhow::Result;
use iced::alignment::{Horizontal, Vertical};
use iced::futures::stream;
use iced::widget::{
    button, column, container, mouse_area, progress_bar, row, scrollable, space, text, Column,
};
use iced::{
    keyboard, theme, window, Background, Border, Color, Element, Font, Length, Padding, Shadow,
    Size, Subscription, Task, Theme,
};
use iced_layershell::reexport::{
    Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption,
};
use iced_layershell::settings::{LayerShellSettings, Settings as LayerSettings, StartMode};
use iced_layershell::to_layer_message;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::model::{pretty_codec, Headset, Snapshot};
use crate::stats::Stats;
use crate::tray::{self, Engine, Flow, Msg, Shared};
use crate::vendor::{VendorCommand, VendorStatus};
use crate::wp_config::APTX_LEVELS;

// A quiet dark palette: neutral surfaces, soft text, one accent that fills a tile when
// the thing it stands for is on, and a muted red only for things that need attention.
const BLACK: Color = Color::from_rgb(0.082, 0.086, 0.098);
const SURFACE: Color = Color::from_rgb(0.149, 0.157, 0.173);
const SURFACE_HI: Color = Color::from_rgb(0.21, 0.22, 0.245);
const WHITE: Color = Color::from_rgb(0.91, 0.91, 0.92);
const GREY: Color = Color::from_rgb(0.62, 0.63, 0.66);
const DIM: Color = Color::from_rgb(0.32, 0.33, 0.36);
/// Soft blue, for text and the selection mark.
const ACCENT: Color = Color::from_rgb(0.353, 0.663, 0.902);
/// The same hue deep enough to carry white text: a tile that is "on".
const ACCENT_TILE: Color = Color::from_rgb(0.12, 0.40, 0.66);
const ACCENT_TILE_HI: Color = Color::from_rgb(0.17, 0.47, 0.75);
/// Muted red, for warnings.
const ACCENT2: Color = Color::from_rgb(0.898, 0.451, 0.478);
const GOOD: Color = Color::from_rgb(0.424, 0.761, 0.553);
const BOX_WIDTH: f32 = 400.0;
const WINDOW: Size = Size::new(BOX_WIDTH, 720.0);
const TILE_HEIGHT: f32 = 68.0;

/// The desktop's sans-serif, by fontconfig, so the HUD matches the rest of the session;
/// iced takes one family name and does not consult fontconfig itself.
fn system_sans() -> &'static str {
    let family = std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", "sans-serif"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "DejaVu Sans".to_string());
    Box::leak(family.into_boxed_str())
}

fn font(weight: iced::font::Weight) -> Font {
    static FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    Font {
        family: iced::font::Family::Name(FAMILY.get_or_init(system_sans)),
        weight,
        stretch: iced::font::Stretch::Normal,
        style: iced::font::Style::Normal,
    }
}

/// Headings: the light cut when the family has one, else regular.
fn light() -> Font {
    font(iced::font::Weight::Light)
}

/// Tile labels.
fn semibold() -> Font {
    font(iced::font::Weight::Semibold)
}

/// How the flyout is put on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    /// A layer surface over the work area, anchored to the tray's corner.
    Layer,
    /// A borderless always-on-top window, placed by the window manager.
    Window,
}

fn pick_backend() -> Backend {
    match std::env::var("BTAUDIOCTL_HUD").ok().as_deref() {
        Some("window") => return Backend::Window,
        Some("layer") => return Backend::Layer,
        _ => {}
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && layer_shell_available() {
        Backend::Layer
    } else {
        Backend::Window
    }
}

/// Asks the compositor whether it offers `zwlr_layer_shell_v1`; the layer-shell runtime
/// aborts on one that does not (GNOME), so the choice is made before it starts.
fn layer_shell_available() -> bool {
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::wl_registry;
    use wayland_client::{Connection, Dispatch, QueueHandle};
    struct Probe;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let Ok((globals, _queue)) = registry_queue_init::<Probe>(&conn) else {
        return false;
    };
    globals
        .contents()
        .with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Settings,
    Stats,
    Aptx,
}

impl Page {
    const ALL: [Page; 4] = [Page::Devices, Page::Settings, Page::Stats, Page::Aptx];
    fn title(self) -> &'static str {
        match self {
            Page::Devices => "devices",
            Page::Settings => "settings",
            Page::Stats => "stats",
            Page::Aptx => "aptx",
        }
    }
}

#[to_layer_message(multi)]
#[derive(Debug, Clone)]
enum Message {
    /// A tray menu activation, or the HUD's own action.
    Act(Msg),
    Tick,
    Refreshed(Shared),
    Acted(Result<Flow, String>),
    Stats(Option<Stats>),
    Open,
    Closed(window::Id),
    Resized(window::Id, Size),
    Page(Page),
    Select(String),
    Key(keyboard::Key),
    Unfocused(window::Id),
    /// A click on the scrim.
    Dismiss,
    /// A click inside the flyout that no control took; keeps it from reaching the scrim.
    Nothing,
}

struct Hud {
    rt: tokio::runtime::Handle,
    engine: Arc<Mutex<Engine>>,
    shared: Shared,
    backend: Backend,
    window: Option<window::Id>,
    /// The surface's size (the work area, for a layer surface).
    screen: Option<Size>,
    /// Where the tray icon was clicked, in screen coordinates, when the host says.
    at: Option<(i32, i32)>,
    page: Page,
    selected: Option<String>,
    stats: Option<Stats>,
    interval: Duration,
    standalone: bool,
    busy: bool,
    error: Option<String>,
}

/// Runs the tray with the HUD. Blocks the calling thread (the window system wants the
/// main thread); `standalone` opens the flyout at once and exits when it closes.
pub fn run(interval_secs: u64, standalone: bool, page: Option<&str>) -> Result<()> {
    let start_page = match page.map(str::to_ascii_lowercase).as_deref() {
        Some("settings") => Page::Settings,
        Some("stats") => Page::Stats,
        Some("aptx") => Page::Aptx,
        _ => Page::Devices,
    };
    let backend = pick_backend();
    tracing::info!("HUD backend: {backend:?}");
    let rt = tokio::runtime::Runtime::new()?;
    let (engine, rx) = rt.block_on(tray::start())?;
    let handle = rt.handle().clone();
    // The runtime must outlive the daemon, which never returns in tray mode.
    let rt: &'static tokio::runtime::Runtime = Box::leak(Box::new(rt));
    let rx = Arc::new(std::sync::Mutex::new(Some(rx)));
    let interval = Duration::from_secs(interval_secs.max(1));
    let boot = move || {
        let hud = Hud {
            rt: handle.clone(),
            engine: Arc::new(Mutex::new(engine_take())),
            shared: Shared::default(),
            backend,
            window: None,
            screen: None,
            at: None,
            page: start_page,
            selected: None,
            stats: None,
            interval,
            standalone,
            busy: false,
            error: None,
        };
        let rx = rx.lock().ok().and_then(|mut r| r.take());
        let tray_stream = match rx {
            Some(rx) => Task::run(
                stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|m| (m, rx)) }),
                Message::Act,
            ),
            None => Task::none(),
        };
        let first = Task::batch([
            hud.refresh(true),
            tray_stream,
            if standalone {
                Task::done(Message::Open)
            } else {
                Task::none()
            },
        ]);
        (hud, first)
    };
    // `boot` may only be called once; the engine is moved out through a cell.
    static ENGINE: std::sync::Mutex<Option<Engine>> = std::sync::Mutex::new(None);
    *ENGINE.lock().unwrap_or_else(|e| e.into_inner()) = Some(engine);
    fn engine_take() -> Engine {
        ENGINE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("the HUD boots once")
    }
    let _keep = rt;
    match backend {
        Backend::Layer => {
            iced_layershell::daemon(boot, || "btaudioctl".to_string(), Hud::update, Hud::view)
                .theme(|_: &Hud, _| metro())
                .style(|_: &Hud, _| theme::Style {
                    background_color: Color::TRANSPARENT,
                    text_color: WHITE,
                })
                .subscription(Hud::subscription)
                .settings(LayerSettings {
                    id: Some("btaudioctl".to_string()),
                    layer_settings: LayerShellSettings {
                        start_mode: StartMode::Background,
                        ..Default::default()
                    },
                    default_font: font(iced::font::Weight::Normal),
                    ..Default::default()
                })
                .run()
                .map_err(|e| anyhow::anyhow!("HUD (layer shell): {e}"))
        }
        Backend::Window => iced::daemon(boot, Hud::update, Hud::view)
            .title(|_: &Hud, _| "Bluetooth audio".to_string())
            .theme(|_: &Hud, _| metro())
            .style(|_: &Hud, _| theme::Style {
                background_color: BLACK,
                text_color: WHITE,
            })
            .default_font(font(iced::font::Weight::Normal))
            .subscription(Hud::subscription)
            .run()
            .map_err(|e| anyhow::anyhow!("HUD (window): {e}")),
    }
}

fn metro() -> Theme {
    Theme::custom(
        "metro".to_string(),
        theme::Palette {
            background: BLACK,
            text: WHITE,
            primary: ACCENT,
            success: GOOD,
            warning: ACCENT,
            danger: ACCENT2,
        },
    )
}

impl Hud {
    fn refresh(&self, force_vendor: bool) -> Task<Message> {
        let engine = self.engine.clone();
        let rt = self.rt.clone();
        Task::perform(
            async move {
                rt.spawn(async move {
                    let mut e = engine.lock().await;
                    e.refresh(force_vendor).await;
                    e.shared.clone()
                })
                .await
                .unwrap_or_default()
            },
            Message::Refreshed,
        )
    }

    fn act(&mut self, msg: Msg) -> Task<Message> {
        self.busy = true;
        let engine = self.engine.clone();
        let rt = self.rt.clone();
        Task::perform(
            async move {
                rt.spawn(async move {
                    let mut e = engine.lock().await;
                    e.set_busy(true).await;
                    let r = e.handle(msg).await.map_err(|e| format!("{e:#}"));
                    if matches!(r, Ok(Flow::Continue)) {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        e.refresh(false).await;
                    }
                    e.set_busy(false).await;
                    r
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            },
            Message::Acted,
        )
    }

    fn fetch_stats(&self) -> Task<Message> {
        let Some(address) = self.selected.clone() else {
            return Task::none();
        };
        let rt = self.rt.clone();
        Task::perform(
            async move {
                rt.spawn(async move {
                    let snap = Snapshot::capture().await.ok()?;
                    let h = snap.find(&address).ok()?;
                    Stats::gather(&snap, h).await.ok()
                })
                .await
                .ok()
                .flatten()
            },
            Message::Stats,
        )
    }

    fn open(&mut self) -> Task<Message> {
        if let Some(id) = self.window {
            return match self.backend {
                Backend::Window => window::gain_focus(id),
                Backend::Layer => Task::none(),
            };
        }
        let shown = match self.backend {
            Backend::Layer => {
                let id = window::Id::unique();
                self.window = Some(id);
                // Anchored to all four edges with no exclusive zone of its own, the
                // surface takes the work area: panels keep their place and stay clickable,
                // and the flyout box inside hugs the corner the tray is in.
                Task::done(Message::NewLayerShell {
                    settings: NewLayerShellSettings {
                        size: None,
                        layer: Layer::Top,
                        anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
                        exclusive_zone: None,
                        margin: None,
                        keyboard_interactivity: KeyboardInteractivity::Exclusive,
                        output_option: OutputOption::Active,
                        events_transparent: false,
                        namespace: Some("btaudioctl".to_string()),
                    },
                    id,
                })
            }
            Backend::Window => {
                let (id, task) = window::open(window::Settings {
                    size: WINDOW,
                    resizable: false,
                    decorations: false,
                    level: window::Level::AlwaysOnTop,
                    position: window::Position::Default,
                    exit_on_close_request: false,
                    ..Default::default()
                });
                self.window = Some(id);
                task.then(window::gain_focus)
            }
        };
        Task::batch([shown, self.fetch_stats()])
    }

    fn close(&mut self) -> Task<Message> {
        match self.window.take() {
            Some(id) => window::close(id),
            None => Task::none(),
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Act(Msg::ToggleHud { at }) => {
                if self.window.is_some() {
                    self.close()
                } else {
                    self.at = at;
                    self.open()
                }
            }
            Message::Act(Msg::Quit) => iced::exit(),
            Message::Act(msg) => self.act(msg),
            Message::Tick => Task::batch([
                self.refresh(false),
                if self.window.is_some() {
                    self.fetch_stats()
                } else {
                    Task::none()
                },
            ]),
            Message::Refreshed(shared) => {
                let first = self.selected.is_none();
                if self.selected.is_none()
                    || !shared.snap.as_ref().is_some_and(|s| {
                        s.headsets
                            .iter()
                            .any(|h| Some(&h.address) == self.selected.as_ref())
                    })
                {
                    self.selected = shared.snap.as_ref().and_then(|s| {
                        s.connected()
                            .next()
                            .or(s.headsets.first())
                            .map(|h| h.address.clone())
                    });
                }
                self.shared = shared;
                if first && self.window.is_some() {
                    self.fetch_stats()
                } else {
                    Task::none()
                }
            }
            Message::Acted(result) => {
                self.busy = false;
                match result {
                    Ok(Flow::Quit) => return iced::exit(),
                    Ok(Flow::ToggleHud) => {
                        return self.update(Message::Act(Msg::ToggleHud { at: None }))
                    }
                    Ok(Flow::Continue) => self.error = None,
                    Err(e) => {
                        tracing::error!("action failed: {e}");
                        self.error = Some(e);
                    }
                }
                self.refresh(false)
            }
            Message::Stats(st) => {
                self.stats = st;
                Task::none()
            }
            Message::Open => self.open(),
            Message::Closed(id) => {
                if self.window == Some(id) {
                    self.window = None;
                }
                if self.standalone {
                    iced::exit()
                } else {
                    Task::none()
                }
            }
            Message::Resized(id, size) => {
                if self.window == Some(id) {
                    self.screen = Some(size);
                }
                Task::none()
            }
            Message::Page(p) => {
                self.page = p;
                if p == Page::Stats {
                    self.fetch_stats()
                } else {
                    Task::none()
                }
            }
            Message::Select(address) => {
                self.selected = Some(address);
                self.fetch_stats()
            }
            Message::Key(key) => {
                if key == keyboard::Key::Named(keyboard::key::Named::Escape) {
                    self.close()
                } else {
                    Task::none()
                }
            }
            Message::Dismiss => self.close(),
            Message::Unfocused(id) => {
                // A layer surface holds the keyboard while open; only a window is closed
                // by losing focus.
                if self.backend == Backend::Window && self.window == Some(id) && !self.standalone {
                    self.close()
                } else {
                    Task::none()
                }
            }
            // The layer-shell runtime acts on its own variants before `update` sees them.
            _ => Task::none(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::time::every(self.interval).map(|_| Message::Tick),
            window::close_events().map(Message::Closed),
            window::resize_events().map(|(id, size)| Message::Resized(id, size)),
            window::events().with(()).map(|(_, (id, e))| match e {
                window::Event::Unfocused => Message::Unfocused(id),
                _ => Message::Tick,
            }),
            keyboard::listen().map(|e| match e {
                keyboard::Event::KeyPressed { key, .. } => Message::Key(key),
                _ => Message::Tick,
            }),
        ])
    }

    /// Which corner of the surface the flyout box sits in: the tray's, when the host
    /// told us where it was clicked, else bottom right.
    fn corner(&self) -> (Horizontal, Vertical) {
        match (self.at, self.screen) {
            (Some((x, y)), Some(s)) if x >= 0 && y >= 0 => (
                if (x as f32) < s.width / 2.0 {
                    Horizontal::Left
                } else {
                    Horizontal::Right
                },
                if (y as f32) < s.height / 2.0 {
                    Vertical::Top
                } else {
                    Vertical::Bottom
                },
            ),
            _ => (Horizontal::Right, Vertical::Bottom),
        }
    }

    fn view(&self, _window: window::Id) -> Element<'_, Message> {
        match self.backend {
            Backend::Window => container(self.flyout(Length::Fill))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(BLACK)),
                    ..Default::default()
                })
                .into(),
            Backend::Layer => {
                let (x, y) = self.corner();
                let boxed = mouse_area(self.flyout(Length::Shrink)).on_press(Message::Nothing);
                let placed = container(boxed)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(x)
                    .align_y(y)
                    .padding(6);
                // The rest of the surface stays clear; a click there only closes the flyout.
                mouse_area(placed).on_press(Message::Dismiss).into()
            }
        }
    }

    /// The flyout box itself: pivot header, the page, a one-line footer.
    fn flyout(&self, body_height: Length) -> Element<'_, Message> {
        let pivot = row(Page::ALL.iter().map(|p| {
            let active = *p == self.page;
            button(
                text(p.title())
                    .size(30)
                    .font(light())
                    .color(if active { WHITE } else { DIM }),
            )
            .padding(Padding::ZERO.right(20))
            .style(flat)
            .on_press(Message::Page(*p))
            .into()
        }))
        .align_y(iced::Alignment::End);
        let body: Element<'_, Message> = match self.page {
            Page::Devices => self.devices(),
            Page::Settings => self.settings_page(),
            Page::Stats => self.stats_page(),
            Page::Aptx => self.aptx_page(),
        };
        let hint = match self.backend {
            Backend::Layer => "esc or tap outside closes",
            Backend::Window => "esc closes",
        };
        let footer = row![
            text(if self.busy {
                "working…".to_string()
            } else if let Some(e) = &self.error {
                e.clone()
            } else {
                String::new()
            })
            .size(12)
            .color(if self.error.is_some() { ACCENT2 } else { GREY }),
            space().width(Length::Fill),
            text(hint).size(12).color(DIM),
        ];
        let max_height = self
            .screen
            .map(|s| s.height - 12.0)
            .unwrap_or(WINDOW.height)
            .max(320.0);
        container(
            column![
                text("BLUETOOTH AUDIO").size(11).color(GREY),
                pivot,
                scrollable(container(body).padding(Padding::ZERO.top(10).right(10)))
                    .height(body_height),
                footer,
            ]
            .spacing(6),
        )
        .width(BOX_WIDTH)
        .max_height(max_height)
        .padding(Padding::new(20.0).top(14.0))
        .style(|_| container::Style {
            background: Some(Background::Color(BLACK)),
            text_color: Some(WHITE),
            ..Default::default()
        })
        .into()
    }

    fn devices(&self) -> Element<'_, Message> {
        let Some(snap) = &self.shared.snap else {
            return text("collecting…").size(18).color(GREY).into();
        };
        if snap.headsets.is_empty() {
            return text("no paired headsets").size(18).color(GREY).into();
        }
        let hero = snap
            .headsets
            .iter()
            .find(|h| Some(&h.address) == self.selected.as_ref())
            .or(snap.headsets.first());
        let mut col = Column::new().spacing(14);
        if let Some(h) = hero {
            col = col.push(self.hero(h, snap));
        }
        let others: Vec<&Headset> = snap
            .headsets
            .iter()
            .filter(|h| Some(h.address.as_str()) != hero.map(|h| h.address.as_str()))
            .collect();
        if !others.is_empty() {
            let mut list = Column::new().spacing(4);
            list = list.push(text("OTHER DEVICES").size(11).color(GREY));
            for h in others {
                list = list.push(self.device_row(h, snap));
            }
            col = col.push(list);
        }
        let playing: Vec<&str> = snap
            .streams
            .iter()
            .filter(|s| s.state == "running")
            .map(|s| s.app.as_str())
            .collect();
        if !playing.is_empty() {
            col = col.push(
                text(format!("playing: {}", playing.join(", ")))
                    .size(13)
                    .color(GREY),
            );
        }
        col.into()
    }

    /// The selected headset: name, state, battery, and its quick-settings tiles.
    fn hero(&self, h: &Headset, snap: &Snapshot) -> Element<'_, Message> {
        let vendor = self.shared.vendor.get(&h.address);
        let mut col = Column::new().spacing(8);
        col = col.push(
            row![
                text(h.label()).size(26).font(light()),
                space().width(Length::Fill),
                dot(h.connected),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
        );
        col = col.push(text(h.short_status()).size(13).color(GREY));
        // BlueZ has no battery for some headsets (AirPods); the vendor channel does.
        if let Some(b) = h.battery.or(vendor.and_then(|v| v.battery)) {
            col = col.push(
                progress_bar(0.0..=100.0, f32::from(b))
                    .length(Length::Fill)
                    .girth(3)
                    .style(move |_| progress_bar::Style {
                        background: Background::Color(DIM),
                        bar: Background::Color(if b <= 15 { ACCENT2 } else { ACCENT }),
                        border: Border::default(),
                    }),
            );
        }
        if let Some(vs) = vendor.filter(|v| !v.parts.is_empty()) {
            col = col.push(
                text(
                    vs.parts
                        .iter()
                        .map(crate::vendor::BatteryPart::render)
                        .collect::<Vec<_>>()
                        .join(" · "),
                )
                .size(12)
                .color(GREY),
            );
        }
        let audio_active = snap.audio_active();
        let addr = h.address.clone();
        let mut tiles: Vec<Element<'_, Message>> = Vec::new();
        if let Some(vs) = vendor {
            if let Some(on) = vs.anc_on {
                let a = addr.clone();
                let state = match (on, vs.anc_strength()) {
                    (true, Some(c)) => format!("on · {c}/{}", vs.cnc_max),
                    (true, None) => "on".to_string(),
                    (false, _) => "off".to_string(),
                };
                tiles.push(tile(
                    "noise cancelling",
                    state,
                    on,
                    (!self.busy).then(|| {
                        Message::Act(Msg::Vendor {
                            address: a.clone(),
                            cmd: VendorCommand::SetAnc(!on),
                        })
                    }),
                ));
            }
        }
        {
            let a = addr.clone();
            let on = h.auto_connect;
            tiles.push(tile(
                "auto-connect",
                if on {
                    "joins when in range".to_string()
                } else {
                    "off · connect by hand".to_string()
                },
                on,
                (!self.busy).then(|| {
                    Message::Act(Msg::AutoConnect {
                        address: a.clone(),
                        on: !on,
                    })
                }),
            ));
        }
        if h.connected {
            let a = addr.clone();
            tiles.push(tile(
                "disconnect",
                if audio_active {
                    "held: audio is playing".to_string()
                } else {
                    "drops the link".to_string()
                },
                false,
                (!self.busy && !audio_active)
                    .then(|| Message::Act(Msg::Disconnect { address: a.clone() })),
            ));
        } else {
            let a = addr.clone();
            tiles.push(tile(
                "connect",
                if h.blocked {
                    "unblocks, then connects".to_string()
                } else {
                    "pairs the link now".to_string()
                },
                false,
                (!self.busy).then(|| Message::Act(Msg::Connect { address: a.clone() })),
            ));
        }
        col = col.push(grid(tiles));
        if let Some(vs) = vendor {
            col = col.push(self.modes(h, vs));
        }
        col.into()
    }

    /// Every generic setting of the selected headset, grouped: toggles as
    /// tiles, choices and levels as chip rows, the rest as plain lines.
    fn settings_page(&self) -> Element<'_, Message> {
        use crate::vendor::{SettingKind, SettingValue};
        let Some(snap) = &self.shared.snap else {
            return text("collecting…").size(18).color(GREY).into();
        };
        let Some(h) = snap
            .headsets
            .iter()
            .find(|h| Some(&h.address) == self.selected.as_ref())
            .or(snap.headsets.first())
        else {
            return text("no paired headsets").size(18).color(GREY).into();
        };
        let Some(vs) = self.shared.vendor.get(&h.address) else {
            let why = if !h.connected {
                "connect it first"
            } else if h.control.is_some() {
                "control channel not open yet"
            } else {
                "no supported control protocol"
            };
            return column![
                text(h.label()).size(26).font(light()),
                text(format!("no vendor settings · {why}"))
                    .size(14)
                    .color(GREY),
            ]
            .spacing(8)
            .into();
        };
        if vs.settings.is_empty() && vs.eq_bands.is_empty() {
            return column![
                text(h.label()).size(26).font(light()),
                text("everything this headset offers is on the devices page")
                    .size(14)
                    .color(GREY),
            ]
            .spacing(8)
            .into();
        }
        let addr = h.address.clone();
        let set = |key: &str, value: String| -> Message {
            Message::Act(Msg::Vendor {
                address: addr.clone(),
                cmd: VendorCommand::Set {
                    key: key.to_string(),
                    value,
                },
            })
        };
        let mut col = Column::new().spacing(12);
        col = col.push(
            row![
                text(h.label()).size(26).font(light()),
                space().width(Length::Fill),
                text(&vs.product).size(12).color(GREY),
            ]
            .align_y(iced::Alignment::End),
        );
        if !vs.eq_bands.is_empty() {
            col = col.push(self.eq_plane(&addr, &vs.eq_bands));
        }
        let mut groups: Vec<&str> = Vec::new();
        for s in &vs.settings {
            if !groups.contains(&s.group.as_str()) {
                groups.push(&s.group);
            }
        }
        for g in groups {
            let mut section = Column::new().spacing(6);
            section = section.push(text(g.to_uppercase()).size(11).color(GREY));
            let mut tiles: Vec<Element<'_, Message>> = Vec::new();
            let mut rows: Vec<Element<'_, Message>> = Vec::new();
            for s in vs.settings.iter().filter(|s| s.group == g) {
                match &s.kind {
                    SettingKind::Toggle => {
                        let on = s.as_bool();
                        let state = match (on, &s.note) {
                            (Some(true), _) => "on".to_string(),
                            (Some(false), _) => "off".to_string(),
                            (None, _) => s.display(),
                        };
                        let next = crate::vendor::onoff(!on.unwrap_or(false)).to_string();
                        tiles.push(tile(
                            &s.label,
                            state,
                            on.unwrap_or(false),
                            (!self.busy && s.writable).then(|| set(&s.key, next.clone())),
                        ));
                    }
                    SettingKind::Choice { options } => {
                        let current = match &s.value {
                            SettingValue::Text(v) => Some(v.as_str()),
                            _ => None,
                        };
                        let mut chips = row![].spacing(4);
                        for o in options {
                            let active = current == Some(o.value.as_str());
                            chips = chips.push(
                                button(text(&o.label).size(13))
                                    .padding([8, 12])
                                    .style(tile_style(active))
                                    .on_press_maybe(
                                        (!self.busy && !active && s.writable)
                                            .then(|| set(&s.key, o.value.clone())),
                                    ),
                            );
                        }
                        rows.push(
                            column![text(&s.label).size(13).color(GREY), chips.wrap()]
                                .spacing(4)
                                .into(),
                        );
                    }
                    SettingKind::Range { min, max } => {
                        let current = match s.value {
                            SettingValue::Int(v) => v,
                            _ => i64::MIN,
                        };
                        let steps = crate::tray::range_steps(*min, *max);
                        let nearest = steps
                            .iter()
                            .copied()
                            .min_by_key(|x| (x - current).abs())
                            .unwrap_or(current);
                        let mut chips = row![].spacing(4);
                        for v in steps {
                            let active = v == nearest;
                            chips = chips.push(
                                button(text(v.to_string()).size(13))
                                    .padding([8, 10])
                                    .style(tile_style(active))
                                    .on_press_maybe(
                                        (!self.busy && !active && s.writable)
                                            .then(|| set(&s.key, v.to_string())),
                                    ),
                            );
                        }
                        rows.push(
                            column![
                                text(format!("{} · {}", s.label, s.display()))
                                    .size(13)
                                    .color(GREY),
                                chips.wrap()
                            ]
                            .spacing(4)
                            .into(),
                        );
                    }
                    SettingKind::Flags { options } => {
                        let on: Vec<String> = match &s.value {
                            SettingValue::List(l) => l.clone(),
                            _ => Vec::new(),
                        };
                        let mut chips = row![].spacing(4);
                        for o in options {
                            let active = on.contains(&o.value);
                            let mut next: Vec<String> =
                                on.iter().filter(|v| **v != o.value).cloned().collect();
                            if !active {
                                next.push(o.value.clone());
                            }
                            chips = chips.push(
                                button(text(&o.label).size(13))
                                    .padding([8, 12])
                                    .style(tile_style(active))
                                    .on_press_maybe(
                                        (!self.busy && s.writable)
                                            .then(|| set(&s.key, next.join(","))),
                                    ),
                            );
                        }
                        rows.push(
                            column![text(&s.label).size(13).color(GREY), chips.wrap()]
                                .spacing(4)
                                .into(),
                        );
                    }
                    SettingKind::Text | SettingKind::Info => {
                        let mut line = format!("{}: {}", s.label, s.display());
                        if let Some(n) = &s.note {
                            line.push_str(" · ");
                            line.push_str(n);
                        }
                        rows.push(text(line).size(13).color(GREY).into());
                    }
                }
            }
            if !tiles.is_empty() {
                section = section.push(grid(tiles));
            }
            for r in rows {
                section = section.push(r);
            }
            col = col.push(section);
        }
        col = col.push(
            text("the cli takes the rest: btaudioctl set <device> <key> <value>")
                .size(12)
                .color(DIM),
        );
        col.into()
    }

    /// Minimal Metro multi-band EQ: vertical sliders arrayed on a horizontal plane.
    fn eq_plane<'a>(
        &self,
        addr: &str,
        bands: &'a [audiodev::schema::EqBand],
    ) -> Element<'a, Message> {
        let mut strip = row![].spacing(6).align_y(iced::Alignment::End);
        for band in bands {
            let step = band.step_db.max(0.5);
            let up_val = (band.value_db + step).min(band.max_db);
            let down_val = (band.value_db - step).max(band.min_db);
            let can_up = !self.busy && band.value_db < band.max_db;
            let can_down = !self.busy && band.value_db > band.min_db;
            let span = (band.max_db - band.min_db).max(1.0);
            let frac = ((band.value_db - band.min_db) / span).clamp(0.0, 1.0);
            let total_h = 72.0f32;
            let fill_h = (total_h * frac).max(3.0);
            let empty_h = (total_h - fill_h).max(0.0);

            let bar = column![
                container(
                    space()
                        .width(Length::Fixed(10.0))
                        .height(Length::Fixed(empty_h))
                )
                .style(|_: &Theme| container::Style {
                    background: Some(Background::Color(SURFACE)),
                    ..Default::default()
                }),
                container(
                    space()
                        .width(Length::Fixed(10.0))
                        .height(Length::Fixed(fill_h))
                )
                .style(|_: &Theme| container::Style {
                    background: Some(Background::Color(ACCENT)),
                    ..Default::default()
                }),
            ]
            .width(Length::Fixed(10.0));

            let id_up = band.id.clone();
            let id_down = band.id.clone();
            let addr_up = addr.to_string();
            let addr_down = addr.to_string();

            let col_band = column![
                button(text("+").size(12))
                    .padding([2, 8])
                    .style(tile_style(false))
                    .on_press_maybe(can_up.then(move || Message::Act(Msg::Vendor {
                        address: addr_up.clone(),
                        cmd: VendorCommand::SetEqBand {
                            band_id: id_up.clone(),
                            value_db: up_val,
                        },
                    }))),
                bar,
                button(text("-").size(12))
                    .padding([2, 8])
                    .style(tile_style(false))
                    .on_press_maybe(can_down.then(move || Message::Act(Msg::Vendor {
                        address: addr_down.clone(),
                        cmd: VendorCommand::SetEqBand {
                            band_id: id_down.clone(),
                            value_db: down_val,
                        },
                    }))),
                text(if (band.value_db - band.value_db.round()).abs() < 0.05 {
                    format!("{:+.0}", band.value_db)
                } else {
                    format!("{:+.1}", band.value_db)
                })
                .size(11)
                .color(WHITE),
                text(&band.label).size(11).color(GREY),
            ]
            .spacing(3)
            .align_x(Horizontal::Center);

            strip = strip.push(col_band);
        }
        column![
            text("EQUALIZER").size(11).color(GREY),
            scrollable(strip).direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::new().width(4).scroller_width(4),
            )),
        ]
        .spacing(6)
        .into()
    }

    /// The vendor's listening modes as a row of small tiles, the active one filled.
    fn modes(&self, h: &Headset, vs: &VendorStatus) -> Element<'_, Message> {
        let addr = h.address.clone();
        let mut modes = row![].spacing(4);
        for m in vs.modes.iter().filter(|m| !m.name.is_empty()) {
            let active = vs.mode_idx == Some(m.idx) && !vs.mode_custom;
            let a = addr.clone();
            let idx = m.idx;
            modes = modes.push(
                button(text(crate::vendor::capitalize(&m.name)).size(13))
                    .padding([9, 12])
                    .style(tile_style(active))
                    .on_press_maybe((!self.busy && !active).then(|| {
                        Message::Act(Msg::Vendor {
                            address: a.clone(),
                            cmd: VendorCommand::SetMode(idx),
                        })
                    })),
            );
        }
        let mut col = Column::new().spacing(6);
        let summary = vs.summary();
        if !summary.is_empty() {
            col = col.push(text(summary).size(13).color(GREY));
        }
        col = col.push(modes.wrap());
        col.into()
    }

    /// A headset other than the selected one: a tap selects it, the trailing button
    /// connects or disconnects it without changing the selection.
    fn device_row(&self, h: &Headset, snap: &Snapshot) -> Element<'_, Message> {
        let addr = h.address.clone();
        let action = if h.connected {
            button(text("disconnect").size(13))
                .style(outlined)
                .padding([7, 12])
                .on_press_maybe((!snap.audio_active() && !self.busy).then(|| {
                    Message::Act(Msg::Disconnect {
                        address: addr.clone(),
                    })
                }))
        } else {
            button(text("connect").size(13))
                .style(outlined)
                .padding([7, 12])
                .on_press_maybe((!self.busy).then(|| {
                    Message::Act(Msg::Connect {
                        address: addr.clone(),
                    })
                }))
        };
        let info = column![
            row![text(h.label()).size(16), dot(h.connected)]
                .spacing(8)
                .align_y(iced::Alignment::Center),
            text(h.short_status()).size(12).color(GREY),
        ]
        .spacing(2)
        .width(Length::Fill);
        mouse_area(
            container(
                row![info, action]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
            )
            .padding(Padding::new(10.0).left(12.0))
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(SURFACE)),
                text_color: Some(WHITE),
                ..Default::default()
            }),
        )
        .on_press(Message::Select(h.address.clone()))
        .into()
    }

    fn stats_page(&self) -> Element<'_, Message> {
        let Some(st) = &self.stats else {
            return text(if self.selected.is_some() {
                "collecting…"
            } else {
                "select a headset on the devices page"
            })
            .size(18)
            .color(GREY)
            .into();
        };
        let mut col = Column::new().spacing(10);
        col = col.push(text(&st.label).size(26).font(light()));
        if !st.connected {
            return col.push(text("not connected").size(16).color(GREY)).into();
        }
        let codec = st.codec.as_deref().map(pretty_codec).unwrap_or("-".into());
        let mut numbers: Vec<Element<'_, Message>> = Vec::new();
        if let Some(p) = &st.plugin {
            if let (Some(l), Some(k)) = (p.level, p.kbps) {
                numbers.push(stat(format!("{k}"), "kbps"));
                numbers.push(stat(format!("{l}"), "level"));
            }
        }
        if let Some(d) = st.transport_delay_ms {
            numbers.push(stat(format!("{d:.0}"), "ms sink delay"));
        }
        if let Some(b) = st.battery {
            numbers.push(stat(format!("{b}"), "% battery"));
        }
        if !numbers.is_empty() {
            col = col.push(grid(numbers));
        }
        col = col.push(
            text(format!(
                "{}  ·  {}{}",
                st.profile.as_deref().unwrap_or("no profile"),
                codec,
                st.transport_volume
                    .map(|v| format!("  ·  volume {v}/127"))
                    .unwrap_or_default()
            ))
            .size(13),
        );
        if let Some(p) = &st.plugin {
            if let Some(row_) = &p.row {
                col = col.push(text(format!("row {row_}")).size(12).color(GREY));
            }
            if let Some(d) = &p.drift {
                col = col.push(
                    text(format!(
                        "backlog {}/{}/{} B   clock {}   ahead {}",
                        d.backlog_min,
                        d.backlog_avg,
                        d.backlog_max,
                        d.ppm.map(|p| format!("{p:+.1} ppm")).unwrap_or("-".into()),
                        d.ahead_ms
                            .map(|a| format!("{a:+.1} ms"))
                            .unwrap_or("-".into()),
                    ))
                    .size(13),
                );
            }
            if !p.levels.is_empty() {
                col = col.push(text("LEVEL CHANGES").size(11).color(GREY));
                let mut list = Column::new().spacing(2);
                for c in p.levels.iter().rev().take(14) {
                    list = list.push(
                        text(format!(
                            "{}  {} → {}  {}k → {}k  {}",
                            c.at, c.from, c.to, c.from_kbps, c.to_kbps, c.reason
                        ))
                        .size(12)
                        .font(Font::MONOSPACE),
                    );
                }
                col = col.push(list);
            }
        }
        for (what, t) in [("output", &st.sink), ("input", &st.source)] {
            if let Some(t) = t {
                if t.rate == 0 {
                    continue;
                }
                col = col.push(
                    text(format!(
                        "pipewire {what}: {} @ {} Hz ({:.1} ms)  wait {}  busy {}  xruns {}",
                        t.quantum,
                        t.rate,
                        t.quantum as f64 * 1000.0 / t.rate as f64,
                        t.wait_us
                            .map(|v| format!("{v:.0} µs"))
                            .unwrap_or("-".into()),
                        t.busy_us
                            .map(|v| format!("{v:.0} µs"))
                            .unwrap_or("-".into()),
                        t.xruns
                    ))
                    .size(12),
                );
            }
        }
        if let Some(h) = &st.hci {
            let s = &h.stats;
            col = col.push(
                text(format!(
                    "{}: tx {} MB / {} acl   rx {} MB / {} acl   errors {}/{}",
                    h.name,
                    s.byte_tx / 1_000_000,
                    s.acl_tx,
                    s.byte_rx / 1_000_000,
                    s.acl_rx,
                    s.err_tx,
                    s.err_rx
                ))
                .size(12)
                .color(GREY),
            );
        }
        if !st.streams.is_empty() {
            col = col.push(
                text(format!("streams: {}", st.streams.join("; ")))
                    .size(12)
                    .color(GREY),
            );
        }
        col.into()
    }

    fn aptx_page(&self) -> Element<'_, Message> {
        let Some(cfg) = &self.shared.aptx else {
            return text("aptX Adaptive plugin is not installed for this user")
                .size(16)
                .color(GREY)
                .into();
        };
        let snap = self.shared.snap.as_ref();
        let audio_active = snap.is_some_and(|s| s.audio_active());
        let mut col = Column::new().spacing(12);
        col = col.push(text("BITRATE CAP").size(11).color(GREY));
        let mut chips = row![].spacing(4);
        let current = cfg.max_level();
        for level in std::iter::once(None).chain(APTX_LEVELS.rev().map(Some)) {
            let active = level == current;
            chips = chips.push(
                button(text(level.map_or("auto".to_string(), |l| l.to_string())).size(13))
                    .padding([9, 14])
                    .style(tile_style(active))
                    .on_press_maybe(
                        (!self.busy && !active)
                            .then_some(Message::Act(Msg::AptxMaxLevel { level })),
                    ),
            );
        }
        col = col.push(chips.wrap());
        let apply_to = snap
            .and_then(|s| s.connected().next().map(|h| h.address.clone()))
            .or_else(|| self.selected.clone());
        let adaptation = cfg.adaptation();
        let ttp_sink = cfg.ttp() == "sink";
        col = col.push(grid(vec![
            tile(
                "adaptation",
                if adaptation {
                    "steps down on backlog, holds before climbing".to_string()
                } else {
                    "off · only the headset's requests".to_string()
                },
                adaptation,
                (!self.busy).then_some(Message::Act(Msg::AptxAdaptation { on: !adaptation })),
            ),
            tile(
                "time to play",
                if ttp_sink {
                    "targets from the headset (longer buffer)".to_string()
                } else {
                    "plugin defaults".to_string()
                },
                ttp_sink,
                (!self.busy).then_some(Message::Act(Msg::AptxTtp { sink: !ttp_sink })),
            ),
            tile(
                "apply",
                if audio_active {
                    "held: audio is playing".to_string()
                } else {
                    "restarts WirePlumber, reconnects".to_string()
                },
                false,
                match (audio_active, apply_to) {
                    (false, Some(address)) if !self.busy => {
                        Some(Message::Act(Msg::AptxApply { address }))
                    }
                    _ => None,
                },
            ),
        ]));
        col = col.push(text("TIMING").size(11).color(GREY));
        col = col.push(
            text(format!(
                "default {}{}",
                cfg.default_timing().label(),
                if self.shared.aptx_overrides_honoured {
                    ""
                } else {
                    " (per-headset overrides wait for the overlay)"
                }
            ))
            .size(13),
        );
        col = col.push(
            text(cfg.render_status(self.shared.aptx_overrides_honoured))
                .size(11)
                .font(Font::MONOSPACE)
                .color(GREY),
        );
        col.into()
    }
}

/// A small round state mark: green when connected.
fn dot<'a>(connected: bool) -> Element<'a, Message> {
    container(space().width(10).height(10))
        .style(move |_| container::Style {
            background: Some(Background::Color(if connected { GOOD } else { DIM })),
            border: Border {
                radius: 5.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

/// A quick-settings tile: label and state in the bottom left, filled with the accent
/// when `on`, greyed with the reason in its state line when there is nothing to press.
fn tile<'a>(
    label: &'a str,
    state: String,
    on: bool,
    press: Option<Message>,
) -> Element<'a, Message> {
    let enabled = press.is_some();
    let state_color = match (enabled, on) {
        (false, _) => DIM,
        (true, true) => Color::from_rgba(1.0, 1.0, 1.0, 0.82),
        (true, false) => GREY,
    };
    button(
        container(
            column![
                text(label).size(14).font(semibold()),
                text(state).size(12).color(state_color),
            ]
            .spacing(2),
        )
        .height(Length::Fill)
        .align_y(Vertical::Bottom),
    )
    .padding(Padding::new(12.0).top(8.0))
    .width(Length::Fill)
    .height(TILE_HEIGHT)
    .style(tile_style(on))
    .on_press_maybe(press)
    .into()
}

/// A read-only tile with one big number.
fn stat<'a>(value: String, label: &'a str) -> Element<'a, Message> {
    container(
        column![
            text(value).size(34).font(light()),
            text(label).size(12).color(GREY)
        ]
        .spacing(0),
    )
    .padding(Padding::new(12.0).top(6.0))
    .width(Length::Fill)
    .height(TILE_HEIGHT + 8.0)
    .align_y(Vertical::Bottom)
    .style(|_| container::Style {
        background: Some(Background::Color(SURFACE)),
        text_color: Some(WHITE),
        ..Default::default()
    })
    .into()
}

/// Two tiles per row, a hairline of background between them.
fn grid(tiles: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    let mut col = Column::new().spacing(4);
    let mut it = tiles.into_iter();
    while let Some(a) = it.next() {
        let b: Element<'_, Message> = match it.next() {
            Some(b) => b,
            None => space().width(Length::Fill).into(),
        };
        col = col.push(row![a, b].spacing(4));
    }
    col.into()
}

fn flat(_: &Theme, _: button::Status) -> button::Style {
    button::Style {
        background: None,
        text_color: WHITE,
        border: Border::default(),
        shadow: Shadow::default(),
        snap: true,
    }
}

fn outlined(_: &Theme, status: button::Status) -> button::Style {
    let (bg, fg, line) = match status {
        button::Status::Hovered | button::Status::Pressed => (SURFACE_HI, WHITE, ACCENT),
        button::Status::Disabled => (Color::TRANSPARENT, DIM, DIM),
        button::Status::Active => (Color::TRANSPARENT, WHITE, GREY),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: fg,
        border: Border {
            color: line,
            width: 1.0,
            radius: 0.0.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Flat Metro tile colours: accent when on, surface when off, hover lightens, pressed
/// darkens, disabled greys the text.
fn tile_style(on: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let (bg, fg) = match (on, status) {
            (_, button::Status::Disabled) => (SURFACE, DIM),
            (true, button::Status::Hovered) => (ACCENT_TILE_HI, WHITE),
            (true, _) => (ACCENT_TILE, WHITE),
            (false, button::Status::Hovered) => (SURFACE_HI, WHITE),
            (false, button::Status::Pressed) => (DIM, WHITE),
            (false, button::Status::Active) => (SURFACE, WHITE),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border::default(),
            shadow: Shadow::default(),
            snap: true,
        }
    }
}
