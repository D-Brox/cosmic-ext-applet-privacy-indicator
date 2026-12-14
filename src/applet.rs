// SPDX-License-Identifier: GPL-3.0-only

use cosmic::iced::futures::{SinkExt, executor::block_on};
use cosmic::surface::surface_task;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::{LazyLock, OnceLock},
    time::{Duration, Instant},
};

use jiff::Zoned;

use cosmic::{
    Application, Apply, Element,
    app::{Core, Task},
    applet::padded_control,
    cosmic_config,
    iced::{
        Alignment, Background, Border, Length, Subscription,
        core::layout::Limits,
        futures::channel::mpsc::Sender,
        stream::channel,
        window::{self, Id as PopupId},
    },
    surface::action::{LiveSettings, app_popup, destroy_popup},
    theme::{Container, Svg, Theme},
    widget::{
        Column, Row, button, container::Style as CtnStyle, divider, icon, layer_container,
        mouse_area, svg::Style as SvgStyle, text,
    },
};
use cosmic_time::{Timeline, anim, chain};

use inotify::EventMask;
use pipewire::{channel::Sender as PwSender, context::ContextRc, main_loop::MainLoopRc};

use crate::{
    CONFIG_VERSION, Config,
    audit::{self, DeviceKind},
    camera::{
        add_watch, get_inotify, is_camera_daemon, open_cameras, procs_using_camera, remove_watch,
    },
    mic_mute::MicMute,
};

static REC_ICON: LazyLock<crate::rec_icon::Id> = LazyLock::new(crate::rec_icon::Id::unique);
static PW_SENDER: OnceLock<PwSender<PwId>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct AppInfo<'s> {
    pub name: Cow<'s, str>,
    pub id: u32,
}

#[derive(Default)]
struct Shared {
    pub microphone: bool,
    pub screenshare: bool,
    pub camera: bool,
}

type PwId = u32;
type CamId = (PathBuf, u32); // pid: u32

struct Share {
    name: String,
    start: Zoned,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CameraShares {
    pub shares: i32,
    pub min: i32, // flatpak has a different PID namespace
}

#[derive(Default)]
pub struct PrivacyIndicator {
    core: Core,
    timeline: Timeline,
    shared: Shared,
    mic_muted: bool,
    microphones: HashMap<PwId, Share>,
    screenshares: HashMap<PwId, Share>,
    cameras: HashMap<CamId, Share>,
    camera_shares: HashMap<PathBuf, CameraShares>,
    camera_procs: HashMap<PathBuf, Vec<AppInfo<'static>>>,
    popup: Option<PopupId>,
    config: Config,
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    RecTick(Instant),
    ScreenShareAdd(PwId, String),
    MicrophoneAdd(PwId, String),
    PipeWireNodeRemove(PwId),
    CameraOpen(PathBuf),
    CameraClose(PathBuf),
    CameraPrevious(HashMap<PathBuf, CameraShares>),
    CameraReset(PathBuf),
    DisconnectNode(PwId),
    TogglePopup,
    ClosePopup(PopupId),
    KillProcess(u32), // PwId or pid
    MicMuted(bool),
    Config(Config),
}

impl Application for PrivacyIndicator {
    type Executor = cosmic::executor::Default;

    type Flags = Config;

    type Message = Message;

    const APP_ID: &'static str = "dev.DBrox.CosmicPrivacyIndicator";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        let mut timeline = Timeline::new();
        timeline.set_chain(chain![REC_ICON]).start();

        let app = PrivacyIndicator {
            core,
            timeline,
            config: flags,
            ..Default::default()
        };

        (app, Task::none())
    }

    fn on_close_requested(&self, id: PopupId) -> Option<Self::Message> {
        if self.popup == Some(id) {
            Some(Message::ClosePopup(id))
        } else {
            None
        }
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let horizontal = self.core.applet.is_horizontal();
        let size = self.core.applet.suggested_size(true);
        let pad = self.core.applet.suggested_padding(true);

        let Shared {
            microphone,
            screenshare,
            camera,
        } = self.shared;

        if !microphone && !screenshare && !camera {
            return self
                .core
                .applet
                .autosize_window("")
                .limits(Limits::NONE)
                .into();
        }

        let mut icons: Vec<Element<Self::Message>> =
            vec![anim![REC_ICON, &self.timeline, size.0].into()];

        let icon_style = Rc::new(|theme: &Theme| SvgStyle {
            color: Some(theme.cosmic().button_color().into()),
        });
        let indicator = |name: &str| {
            icon(icon::from_name(name).into())
                .class(Svg::Custom(icon_style.clone()))
                .size(size.0)
        };

        if camera {
            icons.push(indicator("camera-web-symbolic").into());
        }
        if microphone && self.mic_muted {
            let muted_style = Rc::new(|theme: &Theme| SvgStyle {
                color: Some(theme.cosmic().destructive_text_color().into()),
            });
            icons.push(
                icon(icon::from_name("microphone-sensitivity-muted-symbolic").into())
                    .class(Svg::Custom(muted_style))
                    .size(size.0)
                    .into(),
            );
        } else if microphone {
            icons.push(indicator("audio-input-microphone-symbolic").into());
        }
        if screenshare {
            icons.push(indicator("accessories-screenshot-symbolic").into());
        }

        let container_style = |theme: &Theme| {
            let cosmic = theme.cosmic();
            CtnStyle {
                background: Some(Background::Color(cosmic.primary(true).base.into())),
                border: Border {
                    radius: cosmic.corner_radii.radius_xl.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        };

        let content = if horizontal {
            Row::with_children(icons)
                .spacing(pad.0)
                .apply(layer_container)
        } else {
            Column::with_children(icons)
                .spacing(pad.1)
                .apply(layer_container)
        }
        .padding(pad.0.min(pad.1))
        .class(Container::Custom(Box::new(container_style)));

        self.core
            .applet
            .autosize_window(mouse_area(content).on_press(Message::TogglePopup))
            .limits(Limits::NONE)
            .into()
    }

    fn view_window(&self, _id: window::Id) -> Element<'_, Self::Message> {
        let microphones: Vec<_> = self
            .microphones
            .iter()
            .map(|(&id, pws)| AppInfo {
                name: (&pws.name).into(),
                id,
            })
            .collect();
        let screenshares: Vec<_> = self
            .screenshares
            .iter()
            .map(|(&id, pws)| AppInfo {
                name: (&pws.name).into(),
                id,
            })
            .collect();
        let (daemons, cameras): (Vec<_>, Vec<_>) = self
            .camera_procs
            .values()
            .flatten()
            .partition(|app| is_camera_daemon(&app.name));

        let mut rows: Vec<Element<Self::Message>> = vec![];
        macro_rules! section {
            ($label:expr, $apps:expr $(, $btn_label:expr, $id:ident)?) => {
                if !$apps.is_empty() {
                    if !rows.is_empty() {
                        rows.push(divider::horizontal::default().into());
                    }
                    rows.push(padded_control(text::heading($label)).into());
                    for app in $apps {
                        rows.push(
                            padded_control(
                                Row::new()
                                    .push(text::body(app.name.to_string()).width(Length::Fill))
                                    $(
                                    .push(button::destructive($btn_label)
                                        .on_press_maybe((app.id > 0).then_some(Message::$id(app.id)))
                                    ))?
                                    .align_y(Alignment::Center),
                            )
                            .into(),
                        );
                    }
                }
            };
        }

        section!("Camera", cameras, "Kill", KillProcess);
        section!("Camera (System)", daemons);
        section!("Microphone", microphones, "Disconnect", DisconnectNode);
        section!("Screen Share", screenshares, "Disconnect", DisconnectNode);

        self.core
            .applet
            .popup_container(Column::with_children(rows))
            .into()
    }

    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::Tick => {
                self.shared = Shared {
                    microphone: !self.microphones.is_empty(),
                    screenshare: !self.screenshares.is_empty(),
                    camera: self
                        .camera_shares
                        .values()
                        .fold(0, |acc, CameraShares { shares, min }| acc + shares - min)
                        > 0,
                };
            }
            Message::CameraPrevious(cameras) => {
                self.camera_shares = cameras;
                self.refresh_camera_procs();
            }
            Message::CameraOpen(path) => {
                let v = self
                    .camera_shares
                    .entry(path.clone())
                    .and_modify(|v| v.shares += 1)
                    .or_insert(CameraShares { shares: 1, min: 0 });
                let in_use = v.shares - v.min > 0;
                let current = procs_using_camera(&path);
                if self.config.audit_log && in_use {
                    for app in &current {
                        self.cameras.entry((path.clone(), app.id)).or_insert(Share {
                            name: app.name.to_string(),
                            start: Zoned::now(),
                        });
                    }
                }
                self.camera_procs.insert(path, current);
            }
            Message::CameraClose(path) => {
                self.camera_shares.entry(path.clone()).and_modify(|v| {
                    v.shares -= 1;
                    v.min = v.min.min(v.shares);
                });
                let current: HashSet<u32> = procs_using_camera(&path)
                    .into_iter()
                    .map(|a| a.id)
                    .collect();
                self.cameras.retain(|(p, pid), Share { name, start }| {
                    if p != &path {
                        return true;
                    }
                    if current.contains(pid) {
                        return true;
                    }
                    if self.config.audit_log {
                        audit::record(DeviceKind::Camera, name, start, &Zoned::now());
                    }
                    false
                });
                self.camera_procs
                    .entry(path)
                    .and_modify(|v| v.retain(|AppInfo { id, .. }| current.contains(id)));
            }
            Message::CameraReset(path) => {
                self.cameras.retain(|(p, _), Share { name, start }| {
                    if p != &path {
                        return true;
                    }
                    if self.config.audit_log {
                        audit::record(DeviceKind::Camera, name, start, &Zoned::now());
                    }
                    false
                });
                self.camera_shares.remove(&path);
                self.camera_procs.remove(&path);
            }
            Message::ScreenShareAdd(id, info) => {
                self.screenshares.insert(
                    id,
                    Share {
                        name: info,
                        start: Zoned::now(),
                    },
                );
            }
            Message::MicrophoneAdd(id, info) => {
                self.microphones.insert(
                    id,
                    Share {
                        name: info,
                        start: Zoned::now(),
                    },
                );
            }
            Message::PipeWireNodeRemove(id) => {
                if let Some(pw) = self.screenshares.remove(&id)
                    && self.config.audit_log
                {
                    audit::record(DeviceKind::ScreenShare, &pw.name, &pw.start, &Zoned::now());
                } else if let Some(pw) = self.microphones.remove(&id)
                    && self.config.audit_log
                {
                    audit::record(DeviceKind::Microphone, &pw.name, &pw.start, &Zoned::now());
                }
            }
            Message::RecTick(now) => {
                self.timeline.now(now);
            }
            Message::TogglePopup => {
                if let Some(id) = self.popup.take() {
                    return destroy_popup(id).apply(surface_task);
                }
                self.refresh_camera_procs();
                let live_settings = |state: &mut PrivacyIndicator| {
                    let new_id = window::Id::unique();
                    state.popup = Some(new_id);
                    state.core.applet.get_popup_settings(
                        state.core.main_window_id().unwrap_or(window::Id::RESERVED),
                        new_id,
                        None,
                        None,
                        None,
                    )
                };
                return app_popup(|_| LiveSettings::default(), live_settings, None)
                    .apply(surface_task);
            }
            Message::ClosePopup(id) => {
                self.popup.take_if(|stored_id| stored_id == &id);
            }
            Message::DisconnectNode(id) => {
                if let Some(sender) = PW_SENDER.get() {
                    _ = sender.send(id);
                }
            }
            Message::KillProcess(pid) => {
                if let Err(e) = kill(Pid::from_raw(pid.cast_signed()), Signal::SIGTERM) {
                    println!("Failed to kill process {pid}: {e}");
                }
                self.refresh_camera_procs();
            }
            Message::MicMuted(muted) => self.mic_muted = muted,
            Message::Config(config) => self.config = config,
        }

        if self.popup.is_some()
            && self.microphones.is_empty()
            && self.screenshares.is_empty()
            && self.camera_shares.values().all(|cs| cs.shares <= 0)
            && let Some(id) = self.popup.take()
        {
            return destroy_popup(id).apply(surface_task);
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        let pw_shares = Self::pipewire_subscription();
        let camera_shares = Self::inotify_subscription();
        let config = Self::config_subscription();
        let timeline = if self.should_animate() {
            cosmic::iced::time::every(Duration::from_millis(self.config.refresh))
                .map(Message::RecTick)
        } else {
            Subscription::none()
        };
        let tick = cosmic::iced::time::every(Duration::from_secs(2)).map(|_| Message::Tick);

        Subscription::batch([pw_shares, camera_shares, config, timeline, tick])
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl PrivacyIndicator {
    fn should_animate(&self) -> bool {
        self.config.animated
            && (self.shared.microphone || self.shared.screenshare || self.shared.camera)
    }

    fn refresh_camera_procs(&mut self) {
        self.camera_procs = self
            .camera_shares
            .keys()
            .map(|path| (path.clone(), procs_using_camera(path)))
            .collect();
    }

    pub fn config_subscription() -> Subscription<Message> {
        struct ConfigSubscription;
        cosmic_config::config_subscription(
            std::any::TypeId::of::<ConfigSubscription>(),
            Self::APP_ID.into(),
            CONFIG_VERSION,
        )
        .map(|update| {
            if !update.errors.is_empty() {
                println!(
                    "errors loading config {:?}: {:?}",
                    update.keys, update.errors
                );
            }
            Message::Config(update.config)
        })
    }

    fn pipewire_subscription() -> Subscription<Message> {
        let pw = || {
            channel(100, |output: Sender<_>| async {
                std::thread::spawn(move || {
                    pipewire::init();
                    let main_loop =
                        MainLoopRc::new(None).expect("Failed to create PipeWire main loop");
                    let context = ContextRc::new(&main_loop, None)
                        .expect("Failed to create PipeWire context");
                    let core = context
                        .connect_rc(None)
                        .expect("Failed to connect to PipeWire");
                    let registry = core
                        .get_registry_rc()
                        .expect("Failed to get PipeWire registry");

                    let (sender, receiver) = pipewire::channel::channel::<u32>();
                    _ = PW_SENDER.set(sender);

                    let receiver_registry = registry.clone();
                    let _attached = receiver.attach(main_loop.loop_(), move |id| {
                        receiver_registry.destroy_global(id);
                    });

                    let output_mute = output.clone();
                    let mic_mute = MicMute::new(move |muted| {
                        if let Err(e) = block_on(output_mute.clone().send(Message::MicMuted(muted)))
                        {
                            eprintln!("Failed to send microphone mute event: {e}");
                        }
                    });
                    let mic_mute_remove = mic_mute.clone();
                    let mute_registry = registry.clone();

                    let output_remove = output.clone();
                    let _listener = registry
                        .add_listener_local()
                        .global(move |global| {
                            MicMute::global(&mic_mute, &mute_registry, global);
                            if global.type_.to_str() != "PipeWire:Interface:Node" {
                                return;
                            }
                            let Some(props) = global.props else { return };
                            let name = props
                                .get("application.name")
                                .or_else(|| props.get("node.name"))
                                .unwrap_or("Unknown")
                                .to_string();
                            let Some(media_class) = props.get("media.class") else {
                                return;
                            };
                            let msg = match media_class {
                                "Stream/Input/Video" => {
                                    Some(Message::ScreenShareAdd(global.id, name))
                                }
                                "Stream/Input/Audio" => {
                                    Some(Message::MicrophoneAdd(global.id, name))
                                }
                                _ => None,
                            };
                            if let Some(msg) = msg
                                && let Err(e) = block_on(output.clone().send(msg))
                            {
                                eprintln!("Failed to send PipeWire event: {e}");
                            }
                        })
                        .global_remove(move |id| {
                            mic_mute_remove.borrow_mut().global_remove(id);
                            if let Err(e) = block_on(
                                output_remove.clone().send(Message::PipeWireNodeRemove(id)),
                            ) {
                                eprintln!("Failed to send PipeWire unshare event: {e}");
                            }
                        })
                        .register();
                    main_loop.run();
                });
            })
        };
        Subscription::run(pw)
    }

    fn inotify_subscription() -> Subscription<Message> {
        let inotify = || {
            channel(100, |output: Sender<_>| async {
                std::thread::spawn(move || {
                    if let Err(e) =
                        block_on(output.clone().send(Message::CameraPrevious(open_cameras())))
                    {
                        eprintln!("Failed to send previously open camera event: {e}");
                    }
                    let (mut inotify, mut wd_path) = get_inotify();
                    let mut event_buffer = [0; 4096];

                    loop {
                        for event in inotify
                            .read_events_blocking(&mut event_buffer)
                            .expect("Failed to read events")
                        {
                            match event.mask {
                                EventMask::CREATE | EventMask::ATTRIB => {
                                    if let Some(name) = event.name
                                        && name.to_string_lossy().starts_with("video")
                                    {
                                        let path = PathBuf::from("/dev").join(name);
                                        add_watch(&inotify, &mut wd_path, path);
                                    }
                                }
                                EventMask::DELETE_SELF => {
                                    if let Some(path) = wd_path.get_by_right(&event.wd).cloned() {
                                        remove_watch(&inotify, &mut wd_path, event.wd);
                                        if let Err(e) = block_on(
                                            output.clone().send(Message::CameraReset(path)),
                                        ) {
                                            eprintln!("Failed to send camera reset event: {e}");
                                        }
                                    }
                                }
                                EventMask::OPEN => {
                                    if let Some(path) = wd_path.get_by_right(&event.wd)
                                        && let Err(e) = block_on(
                                            output.clone().send(Message::CameraOpen(path.clone())),
                                        )
                                    {
                                        eprintln!("Failed to send camera open event: {e}");
                                    }
                                }

                                EventMask::CLOSE_WRITE | EventMask::CLOSE_NOWRITE => {
                                    if let Some(path) = wd_path.get_by_right(&event.wd)
                                        && let Err(e) = block_on(
                                            output.clone().send(Message::CameraClose(path.clone())),
                                        )
                                    {
                                        eprintln!("Failed to send camera close event: {e}");
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                });
            })
        };
        Subscription::run(inotify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animation_runs_only_for_visible_indicators() {
        let mut app = PrivacyIndicator::default();

        assert!(!app.should_animate());

        drop(app.update(Message::MicrophoneAdd(1, "Microphone".to_string())));
        drop(app.update(Message::Tick));
        assert!(app.should_animate());

        app.config.animated = false;
        assert!(!app.should_animate());

        app.config.animated = true;
        drop(app.update(Message::PipeWireNodeRemove(1)));
        drop(app.update(Message::Tick));
        assert!(!app.should_animate());
    }
}
