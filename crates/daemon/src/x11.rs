//! X11 desktop backend (Xfce, Plasma on X11, Cinnamon, MATE, LXQt and others). One transparent, input-empty
//! GTK surface per monitor and the shared simulation. Windows, panels, the cursor and fullscreen apps come from
//! the window manager (see ewmh.rs); with a manager that publishes no window list, effects use the screen edges.

use crate::ewmh::{self, Desktop, Output};
use crate::raster::Raster;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windfall_core::config::{Config, Patch, Renderer};
use windfall_core::draw::Batch;
use windfall_core::geom::Rect;
use windfall_core::ipc::{self, Request, Response, State};
use windfall_core::sim::{Params, Scene, Surf, SurfKind, World};

struct MonitorView {
    name: String,
    window: gtk::Window,
    area: gtk::DrawingArea,
    image: Rc<RefCell<gtk::cairo::ImageSurface>>,
    world: World,
    size: (i32, i32),
    output: Output,
    surfs: Vec<Surf>,
    /// The X window id of the overlay (0 until the toolkit has created it).
    xid: Rc<Cell<u32>>,
}

struct UiRequest {
    request: Request,
    reply: mpsc::Sender<Response>,
}

struct AppState {
    config: Config,
    monitors: Vec<MonitorView>,
    requests: mpsc::Receiver<UiRequest>,
    batch: Batch,
    last: Instant,
    last_window_check: Instant,
    last_pin: Instant,
    desktop: Option<Rc<Desktop>>,
    announced: bool,
}

fn gui_command() -> Command {
    let beside = std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name("windfall-gui"))
        .filter(|p| p.exists());
    Command::new(beside.unwrap_or_else(|| "windfall-gui".into()))
}

fn serve(tx: mpsc::Sender<UiRequest>) -> std::io::Result<()> {
    let path = ipc::socket_path();
    if path.exists() {
        if ipc::connect().is_ok() {
            return Err(std::io::ErrorKind::AddrInUse.into());
        }
        let _ = std::fs::remove_file(&path);
    }
    let listener = UnixListener::bind(&path)?;
    std::thread::Builder::new()
        .name("windfall-ipc".into())
        .spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).is_err() {
                        return;
                    }
                    let request = match serde_json::from_str::<Request>(&line) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = writeln!(
                                stream,
                                "{}",
                                serde_json::to_string(&Response::Error {
                                    message: format!("bad request: {e}")
                                })
                                .unwrap_or_default()
                            );
                            return;
                        }
                    };
                    let (reply, wait) = mpsc::channel();
                    if tx.send(UiRequest { request, reply }).is_err() {
                        return;
                    }
                    if let Ok(response) = wait.recv_timeout(Duration::from_secs(2)) {
                        let _ = writeln!(
                            stream,
                            "{}",
                            serde_json::to_string(&response).unwrap_or_default()
                        );
                    }
                });
            }
        })?;
    Ok(())
}

/// Follow the desktop: the cursor on every frame (so pushing through snow is smooth), windows ten times a second.
fn track(s: &mut AppState, now: Instant) {
    let Some(desktop) = s.desktop.clone() else {
        return;
    };
    let windows = (now.duration_since(s.last_window_check) >= Duration::from_millis(100)).then(|| {
        s.last_window_check = now;
        desktop.windows()
    });
    if !s.announced && windows.as_ref().is_some_and(|w| !w.is_empty()) {
        // Said when it first works: at login the window manager may still be starting.
        eprintln!("windfall: tracking windows, panels, cursor and fullscreen apps through the window manager");
        s.announced = true;
    }
    let keep = now.duration_since(s.last_pin) >= Duration::from_millis(400);
    if keep {
        s.last_pin = now;
    }
    let pointer = desktop.pointer();
    let over_fullscreen = s.config.over_fullscreen;
    for m in &mut s.monitors {
        let [mx, my, mw, mh] = m.output.rect;
        let cursor = pointer
            .filter(|(x, y)| *x >= mx && *x < mx + mw && *y >= my && *y < my + mh)
            .map(|(x, y)| [(x - mx) as f32 / m.output.scale, (y - my) as f32 / m.output.scale]);
        if let Some(windows) = windows.as_ref() {
            let (surfs, fullscreen) = ewmh::scene(windows, m.output);
            m.surfs = surfs;
            m.window.set_visible(!fullscreen || over_fullscreen);
        }
        if keep && m.xid.get() != 0 && m.window.is_visible() {
            desktop.keep_overlay(m.xid.get(), m.output.rect);
        }
        if m.surfs.is_empty() {
            continue;
        }
        m.world.set_scene(Scene {
            w: m.size.0 as f32,
            h: m.size.1 as f32,
            surfs: m.surfs.clone(),
            cursor,
        });
    }
}

fn params(c: &Config) -> Params {
    let colors = windfall_core::config::colors_of(c);
    Params {
        effect: c.effect,
        intensity: c.intensity,
        melt: c.melt,
        interact: c.interact,
        wind: c.wind,
        ground: c.ground,
        windows: c.windows,
        layers: c.layers,
        pixel: c.renderer == Renderer::Pixel,
        pixel_size: if c.renderer == Renderer::Pixel {
            c.pixel_size as f32
        } else {
            0.0
        },
        glow: windfall_core::config::glow_for(c),
        element: c.element,
        lights: c.lights,
        lights_color: colors.0,
        hearts: colors.1,
        comet: colors.2,
        flower_tint: colors.3,
    }
}

fn state(s: &AppState) -> State {
    State {
        config: s.config.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        monitors: s.monitors.iter().map(|m| m.name.clone()).collect(),
    }
}

fn respond(s: &AppState, tx: mpsc::Sender<Response>) {
    let _ = tx.send(Response::Ok { state: state(s) });
}

pub fn main() {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
        .unwrap_or_else(|_| "unknown desktop".into());
    eprintln!("windfall: detected {desktop} / X11 session");
    let (tx, rx) = mpsc::channel();
    if let Err(e) = serve(tx) {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            let _ = gui_command().stdin(std::process::Stdio::null()).spawn();
            return;
        }
        eprintln!("windfall: control socket: {e}");
        std::process::exit(1);
    }

    let app = gtk::Application::new(Some("io.github.tak0dan.Windfall"), Default::default());
    let rx = Rc::new(RefCell::new(Some(rx)));
    app.connect_activate(move |app| {
        let Some(display) = gtk::gdk::Display::default() else {
            eprintln!("windfall: GTK could not find the X11 display");
            app.quit();
            return;
        };
        let desktop = Desktop::connect().map(Rc::new);
        let list = display.monitors();
        let mut monitors = Vec::new();
        for i in 0..list.n_items() {
            let Some(monitor) = list
                .item(i)
                .and_then(|o| o.downcast::<gtk::gdk::Monitor>().ok())
            else {
                continue;
            };
            let geometry = monitor.geometry();
            let (w, h) = (geometry.width().max(1), geometry.height().max(1));
            let name = monitor
                .connector()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Monitor-{i}"));
            let image = match gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h) {
                Ok(surface) => Rc::new(RefCell::new(surface)),
                Err(e) => {
                    eprintln!("windfall: cannot allocate X11 overlay for {name}: {e}");
                    continue;
                }
            };
            let area = gtk::DrawingArea::new();
            area.set_content_width(w);
            area.set_content_height(h);
            area.set_focusable(false);
            let draw_image = image.clone();
            area.set_draw_func(move |_, cr, _, _| {
                let _ = cr.set_operator(gtk::cairo::Operator::Source);
                let _ = cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();
                let _ = cr.set_operator(gtk::cairo::Operator::Over);
                let _ = cr.set_source_surface(&*draw_image.borrow(), 0.0, 0.0);
                let _ = cr.paint();
            });
            let window = gtk::Window::new();
            window.set_application(Some(app));
            window.set_title(Some("Windfall overlay"));
            window.set_decorated(false);
            window.set_focusable(false);
            window.set_default_size(w, h);
            window.set_child(Some(&area));
            let css = gtk::CssProvider::new();
            css.load_from_string("window, drawingarea { background-color: transparent; }");
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            let scale = monitor.scale_factor().max(1);
            let xid = Rc::new(Cell::new(0u32));
            let (found, x, shown_on) = (xid.clone(), desktop.clone(), display.clone());
            window.connect_realize(move |window| {
                let Some(surface) = window.surface() else {
                    return;
                };
                surface.set_input_region(&gtk::cairo::Region::create());
                if let (Some(x), Ok(x11)) = (x.as_ref(), surface.downcast::<gdk4_x11::X11Surface>()) {
                    // The window must exist on the server before another connection can change it.
                    shown_on.sync();
                    let id = x11.xid() as u32;
                    x.unmanage(id);
                    found.set(id);
                }
            });
            if desktop.is_none() {
                window.fullscreen_on_monitor(&monitor);
            }
            window.present();
            let output = Output {
                rect: [geometry.x() * scale, geometry.y() * scale, w * scale, h * scale],
                scale: scale as f32,
            };
            let ground = Surf {
                id: 1,
                rect: Rect::new(0.0, h as f32, w as f32, 4000.0),
                z: -1,
                kind: SurfKind::Ground,
                inset: 0.0,
                group: 0,
                shown: true,
            };
            let mut world = World::new(7919 * (i as u64 + 1));
            world.set_scene(Scene {
                w: w as f32,
                h: h as f32,
                surfs: vec![ground],
                cursor: None,
            });
            monitors.push(MonitorView {
                name,
                window,
                area,
                image,
                world,
                size: (w, h),
                output,
                surfs: Vec::new(),
                xid,
            });
        }
        if monitors.is_empty() {
            eprintln!("windfall: no X11 monitors were found");
            app.quit();
            return;
        }
        let Some(requests) = rx.borrow_mut().take() else {
            return;
        };
        let state = Rc::new(RefCell::new(AppState {
            config: Config::load(),
            monitors,
            requests,
            batch: Batch::default(),
            last: Instant::now(),
            last_window_check: Instant::now() - Duration::from_secs(1),
            last_pin: Instant::now() - Duration::from_secs(10),
            desktop,
            announced: false,
        }));
        let state_tick = state.clone();
        let app_quit = app.clone();
        gtk::glib::timeout_add_local(Duration::from_millis(33), move || {
            let mut s = state_tick.borrow_mut();
            while let Ok(msg) = s.requests.try_recv() {
                match msg.request {
                    Request::Get | Request::Subscribe => respond(&s, msg.reply),
                    Request::Set { patch } => {
                        s.config.apply(&patch);
                        s.config.save().ok();
                        respond(&s, msg.reply);
                    }
                    Request::Toggle => {
                        let enabled = !s.config.enabled;
                        s.config.apply(&Patch {
                            enabled: Some(enabled),
                            ..Default::default()
                        });
                        s.config.save().ok();
                        respond(&s, msg.reply);
                    }
                    Request::Clear => {
                        for m in &mut s.monitors {
                            m.world.clear();
                        }
                        respond(&s, msg.reply);
                    }
                    Request::Quit => {
                        s.config.save().ok();
                        respond(&s, msg.reply);
                        app_quit.quit();
                        return gtk::glib::ControlFlow::Break;
                    }
                }
            }
            let now = Instant::now();
            track(&mut s, now);
            let dt = now.duration_since(s.last).as_secs_f32().min(0.1);
            s.last = now;
            let p = params(&s.config);
            let drawing = s.config.drawing();
            let aa = s.config.renderer == Renderer::Smooth;
            let opacity = s.config.opacity;
            let mut batch = std::mem::take(&mut s.batch);
            for m in &mut s.monitors {
                if drawing {
                    m.world.step(dt, &p);
                    batch.clear();
                    m.world.draw(&mut batch, &p);
                    let (w, h) = m.size;
                    let mut surface = m.image.borrow_mut();
                    {
                        if let Ok(mut bytes) = surface.data() {
                            bytes.fill(0);
                            Raster {
                                buf: &mut bytes,
                                w,
                                h,
                                aa,
                                opacity,
                            }
                            .batch(&batch.data, 1.0, 1.0);
                        }
                    }
                    surface.mark_dirty();
                } else {
                    let mut surface = m.image.borrow_mut();
                    {
                        if let Ok(mut bytes) = surface.data() {
                            bytes.fill(0);
                        }
                    }
                    surface.mark_dirty();
                }
                m.area.queue_draw();
            }
            s.batch = batch;
            gtk::glib::ControlFlow::Continue
        });
    });
    let args: Vec<_> = std::env::args().collect();
    let _ = app.run_with_args(&args);
    let _ = std::fs::remove_file(ipc::socket_path());
}
