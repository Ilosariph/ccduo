//! Daemon: Wayland client (virtual pointer, ghost overlay, cursor probe) + evdev + IPC.

use crate::accel;
use crate::ball;
use crate::config::{self, Config};
use crate::core::{Btn, Cmd, Core, Role};
use crate::devices::{self, Batch, Ev, Kind};
use crate::gestures::Emit;
use crate::ghost::{self, CursorImage};
use crate::inject::Injector;
use anyhow::{Context, Result};
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use calloop_wayland_source::WaylandSource;
use evdev::{Device, KeyCode};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

/// Sub-pixel factor for `motion_absolute` integer coordinates.
const ABS_PRECISION: f64 = 16.0;

/// Userdata for protocol objects without events (virtual pointer + manager).
pub struct NoEvents;
impl<I: Proxy> smithay_client_toolkit::dispatch2::Dispatch2<I, App> for NoEvents {
    fn event(&self, _: &mut App, _: &I, _: I::Event, _: &Connection, _: &QueueHandle<App>) {}
}

#[derive(Default)]
struct HoldScrollState {
    travel: f64,
    v: f64,
    h: f64,
}

struct DevEntry {
    dev: Device,
    kind: Kind,
    batch: Batch,
    token: RegistrationToken,
    /// Previous frame time (s), for accel speed.
    last_t: f64,
}

struct GhostSurf {
    layer: LayerSurface,
    output: wl_output::WlOutput,
    scale: i32,
    configured: bool,
    margin: (i32, i32),
}

struct ProbeSurf {
    layer: LayerSurface,
    origin: (f64, f64),
}

#[derive(Clone)]
struct OutRect {
    output: wl_output::WlOutput,
    rect: (f64, f64, f64, f64),
    scale: i32,
}

pub struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    qh: QueueHandle<App>,
    vp_mgr: ZwlrVirtualPointerManagerV1,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    vpointers: Vec<(wl_output::WlOutput, ZwlrVirtualPointerV1)>,
    outputs: Vec<OutRect>,

    core: Core,
    inj: Injector,
    ghost: Option<GhostSurf>,
    ghost_pos: Option<(f64, f64)>,
    cursor_cache: HashMap<i32, CursorImage>,
    probe: Vec<ProbeSurf>,
    /// Mice are opened once the cursor position is known.
    started: bool,

    devices: HashMap<PathBuf, DevEntry>,
    known: HashSet<PathBuf>,
    handle: LoopHandle<'static, App>,
    accel: Option<accel::Curve>,
    ball_mode: ball::Mode,
    ball_writer: ball::Writer,
    /// Secondary middle button held: (press time, toggled already).
    mid_hold: Option<(f64, bool)>,
    /// Hold-to-scroll per role (0 primary, 1 secondary): button held, travelled distance,
    /// sub-unit wheel remainders.
    hold_scroll: [Option<HoldScrollState>; 2],
    /// Deadline a 2nd-cursor click timer is already scheduled for.
    click_tick_at: Option<f64>,
    start: Instant,
    config_path: PathBuf,
    /// Config identity: (symlink target, mtime). Nix store files all have mtime 1, so a Home
    /// Manager switch only shows up as a new symlink target.
    config_mtime: Option<(PathBuf, SystemTime)>,
    pub exit: bool,
}

pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("ccduo.sock")
}

fn mtime(p: &PathBuf) -> Option<(PathBuf, SystemTime)> {
    let target = std::fs::canonicalize(p).ok()?;
    let m = std::fs::metadata(&target).and_then(|m| m.modified()).ok()?;
    Some((target, m))
}

pub fn run(config_path: PathBuf) -> Result<()> {
    let cfg = Config::load(&config_path)?;
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("zwlr_layer_shell_v1 missing")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
    let vp_mgr: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, NoEvents)
        .context("zwlr_virtual_pointer_manager_v1 missing (compositor unsupported)")?;
    if vp_mgr.version() < 2 {
        anyhow::bail!("zwlr_virtual_pointer_manager_v1 v2 required (per-output pointers)");
    }
    let pool = SlotPool::new(64 * 64 * 4, &shm)?;

    let mut event_loop: EventLoop<'static, App> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    WaylandSource::new(conn.clone(), queue)
        .insert(handle.clone())
        .map_err(|e| anyhow::anyhow!("inserting wayland source: {e}"))?;

    let sock = socket_path();
    if UnixStream::connect(&sock).is_ok() {
        anyhow::bail!("ccduo already running ({})", sock.display());
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    listener.set_nonblocking(true)?;
    handle
        .insert_source(Generic::new(listener, Interest::READ, Mode::Level), |_, l, app| {
            while let Ok((s, _)) = l.accept() {
                app.handle_client(s);
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let signals = calloop::signals::Signals::new(&[
        calloop::signals::Signal::SIGINT,
        calloop::signals::Signal::SIGTERM,
    ])?;
    handle
        .insert_source(signals, |_, _, app| app.exit = true)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let cfg_ball_default = cfg.ball_mode.default;
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        pool,
        qh: qh.clone(),
        vp_mgr,
        seat: None,
        pointer: None,
        vpointers: vec![],
        outputs: vec![],
        core: Core::new(cfg),
        inj: Injector::new()?,
        ghost: None,
        ghost_pos: None,
        cursor_cache: HashMap::new(),
        probe: vec![],
        started: false,
        devices: HashMap::new(),
        known: HashSet::new(),
        handle: handle.clone(),
        accel: None,
        ball_mode: cfg_ball_default,
        ball_writer: ball::Writer::new(),
        mid_hold: None,
        hold_scroll: [None, None],
        click_tick_at: None,
        start: Instant::now(),
        config_mtime: mtime(&config_path),
        config_path,
        exit: false,
    };

    // Collect outputs + seat.
    event_loop.dispatch(Duration::from_millis(50), &mut app)?;
    event_loop.dispatch(Duration::from_millis(50), &mut app)?;
    app.refresh_outputs();
    app.refresh_accel();
    app.start_probe();

    // Periodic: device hotplug + config reload.
    handle
        .insert_source(Timer::from_duration(Duration::from_secs(2)), |_, _, app| {
            if app.started {
                app.rescan_devices();
            }
            app.check_config();
            TimeoutAction::ToDuration(Duration::from_secs(2))
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Probe fallback: cursor never entered our surfaces → start at output center.
    handle
        .insert_source(Timer::from_duration(Duration::from_millis(1500)), |_, _, app| {
            if !app.started {
                log::info!("cursor probe timed out, starting at output center");
                let c = app.core.center();
                app.finish_probe(c);
            }
            TimeoutAction::Drop
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    log::info!("ccduo running; socket {}", socket_path().display());
    while !app.exit {
        event_loop.dispatch(None, &mut app)?;
        let _ = conn.flush();
    }
    app.core.release_all();
    app.exec();
    app.restore_ball();
    let _ = conn.flush();
    let _ = std::fs::remove_file(socket_path());
    log::info!("exiting");
    Ok(())
}

impl App {
    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }
    fn time_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    // --- outputs / virtual pointers ---------------------------------------

    fn refresh_outputs(&mut self) {
        let mut outs = vec![];
        for o in self.output_state.outputs() {
            let Some(info) = self.output_state.info(&o) else { continue };
            let (Some(pos), Some(size)) = (info.logical_position, info.logical_size) else {
                continue;
            };
            outs.push(OutRect {
                output: o,
                rect: (pos.0 as f64, pos.1 as f64, size.0 as f64, size.1 as f64),
                scale: info.scale_factor.max(1),
            });
        }
        outs.sort_by(|a, b| a.rect.0.total_cmp(&b.rect.0).then(a.rect.1.total_cmp(&b.rect.1)));
        self.core.layout = outs.iter().map(|o| o.rect).collect();
        self.outputs = outs;

        // Virtual pointer per output (absolute motion maps onto that output).
        self.vpointers.retain(|(o, vp)| {
            let keep = o.is_alive();
            if !keep {
                vp.destroy();
            }
            keep
        });
        // sctk only reports seats announced after startup via new_seat.
        if self.seat.is_none() {
            self.seat = self.seat_state.seats().next();
        }
        if let Some(seat) = self.seat.clone() {
            for o in &self.outputs {
                if !self.vpointers.iter().any(|(w, _)| *w == o.output) {
                    let vp = self.vp_mgr.create_virtual_pointer_with_output(
                        Some(&seat),
                        Some(&o.output),
                        &self.qh,
                        NoEvents,
                    );
                    self.vpointers.push((o.output.clone(), vp));
                }
            }
        }
        log::debug!("layout {:?}", self.core.layout);
    }

    fn output_at(&self, p: (f64, f64)) -> Option<&OutRect> {
        self.outputs
            .iter()
            .find(|o| {
                let r = o.rect;
                p.0 >= r.0 && p.0 < r.0 + r.2 && p.1 >= r.1 && p.1 < r.1 + r.3
            })
            .or(self.outputs.first())
    }

    fn vp_for(&self, out: &wl_output::WlOutput) -> Option<&ZwlrVirtualPointerV1> {
        self.vpointers.iter().find(|(o, _)| o == out).map(|(_, v)| v)
    }

    // --- cursor probe -----------------------------------------------------

    fn start_probe(&mut self) {
        self.started = false;
        self.probe.clear();
        for o in self.outputs.clone() {
            let surface = self.compositor.create_surface(&self.qh);
            let layer = self.layer_shell.create_layer_surface(
                &self.qh,
                surface,
                Layer::Overlay,
                Some("ccduo-probe"),
                Some(&o.output),
            );
            layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.commit();
            self.probe.push(ProbeSurf { layer, origin: (o.rect.0, o.rect.1) });
        }
        if self.probe.is_empty() {
            let c = self.core.center();
            self.finish_probe(c);
        }
    }

    fn finish_probe(&mut self, p: (f64, f64)) {
        self.probe.clear();
        log::info!("cursor at {p:?}");
        self.core.p_pri = p;
        self.core.p_sec = p;
        if !self.started {
            self.started = true;
            self.rescan_devices();
        }
    }

    // --- devices ------------------------------------------------------------

    fn rescan_devices(&mut self) {
        let cfg = self.core.config().devices.clone();
        self.known.retain(|p| p.exists());
        let gone: Vec<PathBuf> =
            self.devices.keys().filter(|p| !p.exists()).cloned().collect();
        for p in gone {
            self.drop_device(&p);
        }
        for path in devices::event_nodes() {
            if self.known.contains(&path) {
                continue;
            }
            let mut dev = match Device::open(&path) {
                Ok(d) => d,
                Err(e) => {
                    log::debug!("{}: {e}", path.display());
                    self.known.insert(path);
                    continue;
                }
            };
            self.known.insert(path.clone());
            let info = devices::info(&path, &dev);
            let Some(kind) = devices::classify(&cfg, &info) else { continue };
            if let Err(e) = dev.set_nonblocking(true) {
                log::warn!("{}: nonblocking: {e}", path.display());
                continue;
            }
            if matches!(kind, Kind::Mouse(_))
                && let Err(e) = dev.grab() {
                    log::warn!("{} ({}): grab failed: {e}", path.display(), info.name);
                    continue;
                }
            let fd = match dev.as_fd().try_clone_to_owned() {
                Ok(fd) => fd,
                Err(e) => {
                    log::warn!("dup fd: {e}");
                    continue;
                }
            };
            let p2 = path.clone();
            let token = match self.handle.insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |_, _, app: &mut App| {
                    Ok(if app.on_readable(&p2) { PostAction::Continue } else { PostAction::Remove })
                },
            ) {
                Ok(t) => t,
                Err(e) => {
                    log::warn!("insert source: {e}");
                    continue;
                }
            };
            log::info!("{} \"{}\" → {:?}", path.display(), info.name, kind);
            let is_sec = kind == Kind::Mouse(Role::Secondary);
            self.devices.insert(path, DevEntry { dev, kind, batch: Batch::default(), token, last_t: 0.0 });
            if is_sec {
                // (Re)connected trackball has its flashed keymap again.
                self.apply_ball_fresh(true);
            }
        }
        self.update_has_secondary();
    }

    fn update_has_secondary(&mut self) {
        let has = self.devices.values().any(|d| d.kind == Kind::Mouse(Role::Secondary));
        if has != self.core.has_secondary {
            self.core.has_secondary = has;
            if !has {
                if self.core.config().devices.secondary.patterns().is_empty() {
                    log::warn!("no [devices] secondary configured — single-mouse mode");
                } else {
                    log::warn!("secondary mouse not present");
                }
                self.core.release_all();
            }
            let now = self.now();
            if !has {
                self.core.set_split(now, false);
            }
            self.exec();
        }
    }

    fn drop_device(&mut self, path: &PathBuf) {
        if let Some(d) = self.devices.remove(path) {
            log::info!("{} removed", path.display());
            self.handle.remove(d.token);
        }
        self.known.remove(path);
    }

    fn drop_all_devices(&mut self) {
        let paths: Vec<PathBuf> = self.devices.keys().cloned().collect();
        for p in paths {
            self.drop_device(&p);
        }
        self.known.clear();
    }

    /// Returns false if the source should be removed.
    fn on_readable(&mut self, path: &PathBuf) -> bool {
        let Some(entry) = self.devices.get_mut(path) else { return false };
        let kind = entry.kind;
        let evs = match devices::read(&mut entry.dev, kind, &mut entry.batch) {
            Ok(e) => e,
            Err(e) => {
                log::info!("{}: {e}", path.display());
                let d = self.devices.remove(path);
                self.known.remove(path);
                drop(d);
                self.update_has_secondary();
                return false;
            }
        };
        for ev in evs {
            match (ev, kind) {
                (Ev::Frame(mut b), Kind::Mouse(role)) => {
                    if role == Role::Secondary {
                        self.filter_mid_hold(&mut b);
                    }
                    let gain = self.accel_gain(path, &b);
                    self.on_frame(role, b, gain);
                }
                // Moved/clicked natively by the compositor; just keep the position in sync.
                (Ev::Frame(b), Kind::Follow) => self.core.on_follow(b.dx, b.dy),
                (Ev::Key(code, v), _) => self.on_hotkey(code, v),
                _ => {}
            }
        }
        self.exec();
        true
    }

    fn accel_gain(&mut self, path: &PathBuf, b: &Batch) -> (f64, f64) {
        let Some(entry) = self.devices.get_mut(path) else { return (1.0, 1.0) };
        let dt_ms = if entry.last_t > 0.0 { (b.time - entry.last_t) * 1000.0 } else { 100.0 };
        if b.dx != 0 || b.dy != 0 {
            entry.last_t = b.time;
        }
        match &self.accel {
            Some(c) if b.dx != 0 || b.dy != 0 => c.gain(b.dx, b.dy, dt_ms),
            _ => (1.0, 1.0),
        }
    }

    // --- ball mode (secondary trackball scroll ↔ move) ----------------------

    fn ball_job(&self, mode: ball::Mode) -> Option<ball::Job> {
        let c = &self.core.config().ball_mode;
        if !c.enabled {
            return None;
        }
        let port = if c.port.is_empty() {
            let (path, _) =
                self.devices.iter().find(|(_, d)| d.kind == Kind::Mouse(Role::Secondary))?;
            match ball::find_port(path) {
                Some(p) => p,
                None => {
                    log::warn!("ball mode: no serial port found for {}", path.display());
                    return None;
                }
            }
        } else {
            PathBuf::from(&c.port)
        };
        let actions = match mode {
            ball::Mode::Scroll => &c.scroll_actions,
            ball::Mode::Move => &c.move_actions,
        };
        let writes =
            c.remap.iter().copied().chain(c.slots.iter().copied().zip(actions.iter().copied())).collect();
        Some(ball::Job { port, layer: c.layer.clone(), writes, fresh: false })
    }

    fn apply_ball(&mut self) {
        self.apply_ball_fresh(false);
    }

    fn apply_ball_fresh(&mut self, fresh: bool) {
        if let Some(mut job) = self.ball_job(self.ball_mode) {
            job.fresh = fresh;
            log::info!("ball mode: {:?}", self.ball_mode);
            self.ball_writer.send(job);
        }
    }

    pub fn set_ball(&mut self, mode: ball::Mode) {
        self.ball_mode = mode;
        self.apply_ball();
    }

    /// Back to the move actions (flashed default) when ccduo exits.
    fn restore_ball(&mut self) {
        self.ball_writer.restore();
    }

    /// Long-press middle on the secondary toggles ball mode; a short press stays a click.
    fn filter_mid_hold(&mut self, b: &mut Batch) {
        let c = &self.core.config().ball_mode;
        if !c.enabled || c.toggle_hold_ms == 0 {
            return;
        }
        let Some(btn) = Btn::parse(&c.toggle_button) else {
            log::warn!("ball mode: toggle_button must be left|right|middle");
            return;
        };
        let mid = btn.code();
        let now = self.now();
        let mut out = Vec::with_capacity(b.buttons.len());
        for (code, pressed) in b.buttons.drain(..) {
            if code != mid {
                out.push((code, pressed));
                continue;
            }
            if pressed {
                self.mid_hold = Some((now, false));
                let wait = Duration::from_millis(c.toggle_hold_ms as u64);
                let r = self.handle.insert_source(Timer::from_duration(wait), move |_, _, app| {
                    if let Some((t, false)) = app.mid_hold
                        && t == now
                    {
                        app.mid_hold = Some((t, true));
                        let m = app.ball_mode.toggled();
                        app.set_ball(m);
                    }
                    TimeoutAction::Drop
                });
                if let Err(e) = r {
                    log::warn!("hold timer: {e}");
                }
            } else if let Some((_, toggled)) = self.mid_hold.take()
                && !toggled
            {
                out.push((mid, true));
                out.push((mid, false));
            }
        }
        b.buttons = out;
    }

    /// Rebuild the accel curve from config.
    fn refresh_accel(&mut self) {
        let p = &self.core.config().accel;
        if self.accel.as_ref().map(|c| c.params()) == Some(p)
            || (self.accel.is_none() && p.is_identity())
        {
            return;
        }
        log::info!("accel: {p:?}");
        self.accel = (!p.is_identity()).then(|| accel::Curve::new(p.clone()));
    }

    /// Hold-to-scroll: while the configured button is held, the device's motion scrolls
    /// instead of moving. Released without (much) motion → normal click.
    /// Returns true if this frame's motion was consumed.
    fn filter_hold_scroll(&mut self, role: Role, b: &mut Batch) -> bool {
        const CLICK_SLOP: f64 = 3.0;
        let i = role as usize;
        let hs = self.core.config().hold_scroll.clone();
        let Some(code) = hs.button(role) else {
            self.hold_scroll[i] = None;
            return false;
        };
        let mut out = Vec::with_capacity(b.buttons.len());
        for (c, pressed) in b.buttons.drain(..) {
            if c != code {
                out.push((c, pressed));
            } else if pressed {
                self.hold_scroll[i] = Some(HoldScrollState::default());
            } else if let Some(st) = self.hold_scroll[i].take()
                && st.travel <= CLICK_SLOP
            {
                out.push((code, true));
                out.push((code, false));
            }
        }
        b.buttons = out;
        let Some(st) = self.hold_scroll[i].as_mut() else { return false };
        if b.dx == 0 && b.dy == 0 {
            return true;
        }
        st.travel += (b.dx as f64).hypot(b.dy as f64);
        let sign = if hs.natural { 1.0 } else { -1.0 };
        st.v += sign * b.dy as f64 * hs.speed;
        st.h += -sign * b.dx as f64 * hs.speed;
        let (v, h) = (st.v.trunc() as i32, st.h.trunc() as i32);
        st.v -= v as f64;
        st.h -= h as f64;
        if v != 0 {
            self.inj.wheel(false, v);
        }
        if h != 0 {
            self.inj.wheel(true, h);
        }
        true
    }

    fn on_frame(&mut self, role: Role, mut b: Batch, gain: (f64, f64)) {
        let now = self.now();
        if !self.filter_hold_scroll(role, &mut b) {
            self.core.on_motion_gain(now, role, b.dx, b.dy, gain);
        }
        for (code, pressed) in b.buttons {
            self.core.on_button(now, role, code, pressed);
        }
        self.exec();
        if b.wheel != 0 || b.wheel_hi.is_some() {
            self.inj.wheel_raw(b.wheel, b.wheel_hi, false);
        }
        if b.hwheel != 0 || b.hwheel_hi.is_some() {
            self.inj.wheel_raw(b.hwheel, b.hwheel_hi, true);
        }
    }

    /// Upstream CCOS F15–F24 hotkeys.
    fn on_hotkey(&mut self, code: u16, v: i32) {
        if v == 2 {
            return;
        }
        let down = v == 1;
        let now = self.now();
        let k = KeyCode::new(code);
        match k {
            KeyCode::KEY_F15 if down => self.core.set_split(now, !self.core.split),
            KeyCode::KEY_F16 if down => self.core.set_shift(now, !self.core.shift),
            KeyCode::KEY_F17 if down => self.core.warp_first(now),
            KeyCode::KEY_F18 if down => self.core.warp_second(now),
            KeyCode::KEY_F19 if !down => self.core.pin_first(),
            KeyCode::KEY_F20 if !down => self.core.pin_second(),
            KeyCode::KEY_F21 => self.core.second_button(now, Btn::Left.code(), down),
            KeyCode::KEY_F22 => self.core.second_button(now, Btn::Right.code(), down),
            KeyCode::KEY_F23 => self.core.second_button(now, Btn::Middle.code(), down),
            _ => {}
        }
    }

    // --- command execution --------------------------------------------------

    fn exec(&mut self) {
        let cmds = self.core.take();
        let t = self.time_ms();
        let mut pointer_dirty: Option<ZwlrVirtualPointerV1> = None;
        for c in cmds {
            match c {
                Cmd::MoveTo(x, y) => {
                    let Some(o) = self.output_at((x, y)).cloned() else { continue };
                    let Some(vp) = self.vp_for(&o.output).cloned() else {
                        log::warn!("no virtual pointer for output at ({x}, {y})");
                        continue;
                    };
                    let r = o.rect;
                    let lx = ((x - r.0).clamp(0.0, r.2 - 0.01) * ABS_PRECISION) as u32;
                    let ly = ((y - r.1).clamp(0.0, r.3 - 0.01) * ABS_PRECISION) as u32;
                    vp.motion_absolute(
                        t,
                        lx,
                        ly,
                        (r.2 * ABS_PRECISION) as u32,
                        (r.3 * ABS_PRECISION) as u32,
                    );
                    vp.frame();
                    pointer_dirty = Some(vp);
                }
                Cmd::Button(code, pressed) => {
                    let vp = pointer_dirty.clone().or_else(|| {
                        let o = self.output_at(self.core.p_pri)?;
                        self.vp_for(&o.output).cloned()
                    });
                    if let Some(vp) = vp {
                        use wayland_client::protocol::wl_pointer::ButtonState;
                        let st = if pressed { ButtonState::Pressed } else { ButtonState::Released };
                        vp.button(t, code, st);
                        vp.frame();
                    }
                }
                Cmd::Emit(e) => self.emit(e),
                Cmd::Ghost(p) => self.ghost_pos = p,
                Cmd::Ring(x, y) => log::debug!("ring fx at {x},{y} (not implemented)"),
            }
        }
        self.update_ghost();
        self.schedule_click_tick();
    }

    /// Held-back 2nd-cursor click → wake up at its deadline to turn it into a press/drag.
    fn schedule_click_tick(&mut self) {
        let Some(d) = self.core.pending_deadline() else {
            return;
        };
        if self.click_tick_at == Some(d) {
            return;
        }
        self.click_tick_at = Some(d);
        let wait = Duration::from_secs_f64((d - self.now()).max(0.0));
        let r = self.handle.insert_source(Timer::from_duration(wait), |_, _, app| {
            app.click_tick_at = None;
            let now = app.now();
            app.core.tick(now);
            app.exec();
            TimeoutAction::Drop
        });
        if let Err(e) = r {
            log::warn!("click timer: {e}");
        }
    }

    fn emit(&mut self, e: Emit) {
        let s = self.core.config().actions.scroll_scale;
        let sc = |v: i32| (v as f64 * s).round() as i32;
        match e {
            Emit::Wheel(v) => self.inj.wheel(false, sc(v)),
            Emit::HWheel(v) => self.inj.wheel(true, sc(v)),
            Emit::ModWheel(v, h, m) => self.inj.mod_wheel(m, h, sc(v)),
            Emit::Keys(c) => self.inj.keys(c),
            Emit::Zoom(v) => self.inj.zoom(v),
            Emit::VolumeUp => self.inj.tap(KeyCode::KEY_VOLUMEUP),
            Emit::VolumeDown => self.inj.tap(KeyCode::KEY_VOLUMEDOWN),
            Emit::TabRight => self.inj.combo(&[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_TAB]),
            Emit::TabLeft => {
                self.inj.combo(&[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_TAB])
            }
            Emit::ChangeApp => {
                let o = self.core.config().actions.change_app.clone();
                self.inj.run_output(&o);
            }
            Emit::ShowDesktop => {
                let o = self.core.config().actions.show_desktop.clone();
                self.inj.run_output(&o);
            }
            // Handled inside Core.
            Emit::SplitMerge | Emit::WarpFirst | Emit::WarpSecond => {}
        }
    }

    // --- ghost cursor ---------------------------------------------------------

    fn cursor_image(&mut self, scale: i32) -> &CursorImage {
        let g = self.core.config().ghost.clone();
        self.cursor_cache.entry(scale).or_insert_with(|| ghost::load(&g, scale))
    }

    fn update_ghost(&mut self) {
        let Some(p) = self.ghost_pos else {
            self.ghost = None;
            return;
        };
        let Some(o) = self.output_at(p).cloned() else { return };
        if self.ghost.as_ref().is_some_and(|g| g.output != o.output || g.scale != o.scale) {
            self.ghost = None;
        }
        let img = self.cursor_image(o.scale).clone();
        let margin = (
            (p.0 - o.rect.0 - img.hot.0).round() as i32,
            (p.1 - o.rect.1 - img.hot.1).round() as i32,
        );
        match &mut self.ghost {
            Some(g) => {
                if g.margin != margin {
                    g.margin = margin;
                    g.layer.set_margin(margin.1, 0, 0, margin.0);
                    if g.configured {
                        g.layer.commit();
                    }
                }
            }
            None => {
                let surface = self.compositor.create_surface(&self.qh);
                let layer = self.layer_shell.create_layer_surface(
                    &self.qh,
                    surface,
                    Layer::Overlay,
                    Some("ccduo-ghost"),
                    Some(&o.output),
                );
                layer.set_anchor(Anchor::TOP | Anchor::LEFT);
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                layer.set_size(img.logical.0, img.logical.1);
                layer.set_margin(margin.1, 0, 0, margin.0);
                if let Ok(region) = Region::new(&self.compositor) {
                    layer.wl_surface().set_input_region(Some(region.wl_region()));
                }
                layer.commit();
                self.ghost = Some(GhostSurf {
                    layer,
                    output: o.output.clone(),
                    scale: o.scale,
                    configured: false,
                    margin,
                });
            }
        }
    }

    fn draw_ghost(&mut self) {
        let Some(scale) = self.ghost.as_ref().map(|g| g.scale) else { return };
        let img = self.cursor_image(scale).clone();
        let (w, h) = (img.buf_size.0 as i32, img.buf_size.1 as i32);
        let Ok((buffer, canvas)) =
            self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
        else {
            log::warn!("shm buffer alloc failed");
            return;
        };
        canvas[..img.pixels.len()].copy_from_slice(&img.pixels);
        let g = self.ghost.as_mut().unwrap();
        let surf = g.layer.wl_surface();
        surf.set_buffer_scale(scale);
        surf.damage_buffer(0, 0, w, h);
        if buffer.attach_to(surf).is_ok() {
            g.layer.commit();
        }
    }

    // --- IPC -------------------------------------------------------------------

    fn handle_client(&mut self, s: UnixStream) {
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
        let mut line = String::new();
        if BufReader::new(&s).read_line(&mut line).is_err() {
            return;
        }
        let reply = self.command(line.trim());
        self.exec();
        let mut s = s;
        let _ = writeln!(s, "{reply}");
    }

    pub fn command(&mut self, line: &str) -> String {
        let args: Vec<&str> = line.split_whitespace().collect();
        let now = self.now();
        let onoff = |a: Option<&&str>, cur: bool| match a.copied() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            None | Some("toggle") => Some(!cur),
            _ => None,
        };
        match args.as_slice() {
            ["toggle-split"] => self.core.set_split(now, !self.core.split),
            ["split", rest @ ..] => match onoff(rest.first(), self.core.split) {
                Some(v) => self.core.set_split(now, v),
                None => return "err: expected on|off|toggle".into(),
            },
            ["toggle-shift"] => self.core.set_shift(now, !self.core.shift),
            ["shift", rest @ ..] => match onoff(rest.first(), self.core.shift) {
                Some(v) => self.core.set_shift(now, v),
                None => return "err: expected on|off|toggle".into(),
            },
            ["move-to", x, y] => {
                let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>()) else {
                    return "err: move-to X Y".into();
                };
                self.core.move_to((x, y));
            }
            ["warp-first"] => self.core.warp_first(now),
            ["warp-second"] => self.core.warp_second(now),
            ["pin-first"] => self.core.pin_first(),
            ["pin-second"] => self.core.pin_second(),
            ["second-click", b, rest @ ..] => {
                let Some(btn) = Btn::parse(b) else {
                    return "err: button must be left|right|middle".into();
                };
                match rest.first().copied() {
                    Some("down") => self.core.second_button(now, btn.code(), true),
                    Some("up") => self.core.second_button(now, btn.code(), false),
                    None => {
                        self.core.second_button(now, btn.code(), true);
                        self.exec();
                        self.core.second_button(now, btn.code(), false);
                    }
                    _ => return "err: expected down|up".into(),
                }
            }
            ["resync"] => {
                self.start_probe_resync();
                return "ok: move the mouse to resync cursor position".into();
            }
            ["reload"] => {
                return match self.reload() {
                    Ok(()) => "ok".into(),
                    Err(e) => format!("err: {e:#}"),
                };
            }
            ["ball-mode", rest @ ..] => {
                if !self.core.config().ball_mode.enabled {
                    return "err: [ball_mode] enabled = false".into();
                }
                let m = match rest.first().copied() {
                    Some("scroll") => ball::Mode::Scroll,
                    Some("move") => ball::Mode::Move,
                    None | Some("toggle") => self.ball_mode.toggled(),
                    _ => return "err: expected scroll|move|toggle".into(),
                };
                self.set_ball(m);
            }
            ["status"] => return self.status(),
            ["quit"] => self.exit = true,
            _ => {
                return "err: unknown command (toggle-split, split on|off, toggle-shift, \
                        shift on|off, warp-first, warp-second, pin-first, pin-second, \
                        second-click left|right|middle [down|up], ball-mode scroll|move|toggle, resync, reload, status, quit)"
                    .into()
            }
        }
        "ok".into()
    }

    fn status(&self) -> String {
        let devs: Vec<String> = self
            .devices
            .iter()
            .map(|(p, d)| {
                format!("{:?} {} \"{}\"", d.kind, p.display(), d.dev.name().unwrap_or("?"))
            })
            .collect();
        serde_json::json!({
            "profile": config::PROFILE_NAMES[self.core.profile_idx()],
            "split": self.core.split,
            "shift": self.core.shift,
            "primary": self.core.p_pri,
            "secondary": self.core.p_sec,
            "has_secondary": self.core.has_secondary,
            "ball_mode": self.core.config().ball_mode.enabled.then_some(self.ball_mode),
            "devices": devs,
            "layout": self.core.layout,
        })
        .to_string()
    }

    fn start_probe_resync(&mut self) {
        // Keep devices; only re-learn the cursor position.
        let was = self.started;
        self.start_probe();
        self.started = was;
    }

    fn reload(&mut self) -> Result<()> {
        let cfg = Config::load(&self.config_path)?;
        self.config_mtime = mtime(&self.config_path);
        self.cursor_cache.clear();
        self.ghost = None;
        self.core.set_config(cfg);
        self.refresh_accel();
        self.drop_all_devices();
        if self.started {
            self.rescan_devices();
        }
        self.exec();
        log::info!("config reloaded");
        Ok(())
    }

    fn check_config(&mut self) {
        let m = mtime(&self.config_path);
        if m != self.config_mtime {
            self.config_mtime = m;
            if let Err(e) = self.reload() {
                log::error!("config reload failed, keeping old config: {e:#}");
            }
        }
    }
}

// --- sctk handlers -------------------------------------------------------------

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.refresh_outputs();
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.refresh_outputs();
        self.cursor_cache.clear();
        self.ghost = None;
        self.update_ghost();
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.refresh_outputs();
        self.ghost = None;
        self.update_ghost();
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.ghost.as_ref().is_some_and(|g| &g.layer == layer) {
            self.ghost = None;
        }
        self.probe.retain(|p| &p.layer != layer);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(g) = self.ghost.as_mut().filter(|g| &g.layer == layer) {
            if !g.configured {
                g.configured = true;
                self.draw_ghost();
            }
            return;
        }
        if self.probe.iter().any(|p| &p.layer == layer) {
            // Fully transparent buffer so the pointer can enter the surface.
            let (w, h) = (configure.new_size.0.max(1) as i32, configure.new_size.1.max(1) as i32);
            if let Ok((buffer, canvas)) =
                self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
            {
                canvas.fill(0);
                let surf = layer.wl_surface();
                surf.damage_buffer(0, 0, w, h);
                if buffer.attach_to(surf).is_ok() {
                    layer.commit();
                }
            }
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.is_none() {
            self.seat = Some(seat);
            self.refresh_outputs();
        }
    }
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Pointer
            && let Some(p) = self.pointer.take() {
                p.release();
            }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for e in events {
            if !matches!(e.kind, PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. }) {
                continue;
            }
            if let Some(p) = self.probe.iter().find(|p| p.layer.wl_surface() == &e.surface) {
                let pos = (p.origin.0 + e.position.0, p.origin.1 + e.position.1);
                self.finish_probe(pos);
                self.exec();
                return;
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
