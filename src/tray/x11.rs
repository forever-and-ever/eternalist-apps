// AppIndicator does not report primary activation. XEmbed lets the same tray
// entry reveal the application.
use super::{Signal, TrayFace, TraySpec};
use crate::ProductIdentity;
use crate::x11_render::{argb_bytes, argb32_format};
use anyhow::{Context as _, Result, bail, ensure};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use std::{
    io::{ErrorKind, Read as _, Write as _},
    os::{fd::AsFd as _, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
use x11rb::protocol::xproto::Screen;
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection as _,
    protocol::{
        Event,
        randr::ConnectionExt as _,
        render::{ConnectionExt as _, CreatePictureAux, PictOp, Picture},
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, BackPixmap, ButtonPressEvent, Char2b, ClientMessageEvent,
            ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
            Gcontext, GrabMode, ImageFormat, ImageOrder, InputFocus, MapState, PropMode, StackMode,
            Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const ICON_SIZE: u16 = 24;
const MENU_MIN_WIDTH: u16 = 104;
const MENU_HORIZONTAL_PADDING: i16 = 13;
const MENU_HEIGHT: u16 = 30;
const MENU_BORDER: u16 = 1;
const DOCK_REQUEST: u32 = 0;
const XEMBED_MAPPED: u32 = 1;
const MENU_GAP: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DesktopRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl DesktopRect {
    fn right(self) -> i32 {
        self.x + self.width
    }

    fn bottom(self) -> i32 {
        self.y + self.height
    }

    fn distance_squared(self, [x, y]: [i32; 2]) -> i64 {
        let nearest_x = x.clamp(self.x, self.right() - 1);
        let nearest_y = y.clamp(self.y, self.bottom() - 1);
        i64::from(x - nearest_x).pow(2) + i64::from(y - nearest_y).pow(2)
    }
}

fn nearest_monitor(monitors: &[DesktopRect], point: [i32; 2]) -> Option<DesktopRect> {
    monitors
        .iter()
        .copied()
        .filter(|monitor| monitor.width > 0 && monitor.height > 0)
        .min_by_key(|monitor| monitor.distance_squared(point))
}

fn popup_origin(monitor: DesktopRect, anchor: DesktopRect, [width, height]: [i32; 2]) -> [i32; 2] {
    let x = (anchor.right() - width).clamp(monitor.x, (monitor.right() - width).max(monitor.x));
    let below = anchor.bottom() + MENU_GAP;
    let above = anchor.y - MENU_GAP - height;
    let desired_y = if below + height <= monitor.bottom() {
        below
    } else {
        above
    };
    let y = desired_y.clamp(monitor.y, (monitor.bottom() - height).max(monitor.y));
    [x, y]
}

struct Atoms {
    selection: Atom,
    opcode: Atom,
}

struct X11Tray {
    conn: RustConnection,
    screen: usize,
    root: Window,
    root_width: u16,
    root_height: u16,
    icon: Window,
    menu: Window,
    resting: TrayFace,
    lit: Option<TrayFace>,
    lamp: bool,
    /// The face as fitted to the icon window, with the edge and lamp it was fitted for.
    source: Option<(Picture, (u16, bool))>,
    icon_picture: Picture,
    menu_width: u16,
    quit_label: Vec<u8>,
    menu_gc: Gcontext,
    atoms: Atoms,
    owner: Window,
    menu_live: bool,
    available: Arc<AtomicBool>,
    emit: Box<dyn Fn(Signal) + Send + Sync>,
}

impl X11Tray {
    fn forge(
        TraySpec {
            product,
            resting,
            lit,
            quit_label,
            ..
        }: TraySpec,
        available: Arc<AtomicBool>,
        emit: impl Fn(Signal) + Send + Sync + 'static,
    ) -> Result<Self> {
        let (conn, screen_number) = RustConnection::connect(None).context("connect to X11")?;
        let screen = &conn.setup().roots[screen_number];
        let root = screen.root;
        let (root_width, root_height) = (screen.width_in_pixels, screen.height_in_pixels);
        let atoms = Atoms {
            selection: intern(&conn, &format!("_NET_SYSTEM_TRAY_S{screen_number}"))?,
            opcode: intern(&conn, "_NET_SYSTEM_TRAY_OPCODE")?,
        };
        let icon = forge_icon(&conn, screen, product, intern(&conn, "_XEMBED_INFO")?)?;
        let (menu, menu_gc, menu_width, quit_label) =
            forge_menu(&conn, screen, product, quit_label)?;
        let icon_picture = forge_target(&conn, screen_number, icon)?;
        // Subscribe before querying the current owner so an intervening
        // replacement cannot be lost before the worker reads its first event.
        conn.xfixes_query_version(2, 0)?
            .reply()
            .context("negotiate XFixes tray notifications")?;
        conn.xfixes_select_selection_input(
            icon,
            atoms.selection,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?
        .check()
        .context("watch X11 tray manager ownership")?;

        let mut tray = Self {
            conn,
            screen: screen_number,
            root,
            root_width,
            root_height,
            icon,
            menu,
            resting,
            lit,
            lamp: false,
            source: None,
            icon_picture,
            menu_width,
            quit_label,
            menu_gc,
            atoms,
            owner: NONE,
            menu_live: false,
            available,
            emit: Box::new(emit),
        };
        tray.reconcile_owner()?;
        Ok(tray)
    }

    fn run(&mut self, wake: &UnixStream) -> Result<()> {
        loop {
            // A reply can buffer X events even after the socket stops being
            // readable. Check it first, keeping shutdown fair under a flood.
            let mut empty = false;
            for _ in 0..64 {
                let Some(event) = self.conn.poll_for_event().context("poll tray events")? else {
                    empty = true;
                    break;
                };
                self.heed(&event)?;
            }
            let mut descriptors = [
                PollFd::new(self.conn.stream().as_fd(), PollFlags::POLLIN),
                PollFd::new(wake.as_fd(), PollFlags::POLLIN),
            ];
            let timeout = if empty {
                PollTimeout::NONE
            } else {
                PollTimeout::ZERO
            };
            match poll(&mut descriptors, timeout) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error).context("wait for tray events"),
            }
            let roused = |descriptor: &PollFd<'_>, events: PollFlags| {
                descriptor
                    .revents()
                    .is_some_and(|raised| raised.intersects(events))
            };
            let nudged = roused(&descriptors[1], PollFlags::all());
            let severed = roused(
                &descriptors[0],
                PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL,
            );
            if nudged {
                // The owner writes each lamp state it asks for as a byte, of which the last
                // stands, and hangs up to end the tray.
                let mut bytes = [0; 64];
                match (&*wake).read(&mut bytes) {
                    Ok(0) => return Ok(()),
                    Ok(read) => {
                        self.lamp = bytes[read - 1] != 0;
                        self.paint_icon()?;
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(error).context("read the tray's wake"),
                }
            }
            if severed {
                bail!("X11 tray connection closed");
            }
        }
    }

    fn reconcile_owner(&mut self) -> Result<()> {
        let owner = self
            .conn
            .get_selection_owner(self.atoms.selection)?
            .reply()
            .context("query X11 tray owner")?
            .owner;
        if owner != self.owner {
            self.owner = owner;
            self.available.store(false, Ordering::Release);
            if owner != NONE {
                let dock = ClientMessageEvent::new(
                    32,
                    owner,
                    self.atoms.opcode,
                    [CURRENT_TIME, DOCK_REQUEST, self.icon, 0, 0],
                );
                let _sent = self
                    .conn
                    .send_event(false, owner, EventMask::NO_EVENT, dock)?;
                self.conn.flush().context("dock X11 tray icon")?;
            }
        }
        self.refresh_availability()
    }

    fn refresh_availability(&self) -> Result<()> {
        let available = self.owner != NONE
            && self.conn.query_tree(self.icon)?.reply()?.parent != self.root
            && self
                .conn
                .get_window_attributes(self.icon)?
                .reply()?
                .map_state
                != MapState::UNMAPPED;
        self.available.store(available, Ordering::Release);
        Ok(())
    }

    fn heed(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::XfixesSelectionNotify(event) if event.selection == self.atoms.selection => {
                self.reconcile_owner()?;
            }
            Event::MapNotify(event) if event.window == self.icon => self.refresh_availability()?,
            Event::UnmapNotify(event) if event.window == self.icon => {
                self.refresh_availability()?;
            }
            Event::ReparentNotify(event) if event.window == self.icon => {
                self.refresh_availability()?;
            }
            Event::DestroyNotify(event) if event.window == self.icon => {
                bail!("tray manager destroyed the icon")
            }
            Event::Expose(event) if event.window == self.icon => self.paint_icon()?,
            Event::ConfigureNotify(event) if event.window == self.icon => self.paint_icon()?,
            Event::ButtonPress(event) if event.event == self.icon => {
                self.click_icon(event)?;
            }
            Event::Expose(event) if event.window == self.menu => self.paint_menu()?,
            Event::ButtonPress(event) if self.menu_live => self.click_menu(event)?,
            Event::KeyPress(_) if self.menu_live => self.hide_menu()?,
            _ => {}
        }
        Ok(())
    }

    fn click_icon(&mut self, event: &ButtonPressEvent) -> Result<()> {
        match event.detail {
            1 => (self.emit)(Signal::Reveal),
            3 => self.show_menu(event.root_x, event.root_y)?,
            _ => {}
        }
        Ok(())
    }

    fn show_menu(&mut self, root_x: i16, root_y: i16) -> Result<()> {
        let point = [i32::from(root_x), i32::from(root_y)];
        let monitor = self.monitor_at(point);
        let anchor = self.icon_rect().unwrap_or(DesktopRect {
            x: point[0] - i32::from(ICON_SIZE) / 2,
            y: point[1] - i32::from(ICON_SIZE) / 2,
            width: i32::from(ICON_SIZE),
            height: i32::from(ICON_SIZE),
        });
        let [x, y] = popup_origin(
            monitor,
            anchor,
            [
                i32::from(self.menu_width + 2 * MENU_BORDER),
                i32::from(MENU_HEIGHT + 2 * MENU_BORDER),
            ],
        );
        let _configured = self.conn.configure_window(
            self.menu,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE),
        )?;
        let _mapped = self.conn.map_window(self.menu)?;
        let _focused =
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, self.menu, CURRENT_TIME)?;
        let _grab = self
            .conn
            .grab_pointer(
                false,
                self.menu,
                EventMask::BUTTON_PRESS,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                NONE,
                NONE,
                CURRENT_TIME,
            )?
            .reply();
        self.menu_live = true;
        self.conn.flush().context("show tray menu")?;
        Ok(())
    }

    fn icon_rect(&self) -> Option<DesktopRect> {
        let geometry = self.conn.get_geometry(self.icon).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(self.icon, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some(DesktopRect {
            x: i32::from(origin.dst_x),
            y: i32::from(origin.dst_y),
            width: i32::from(geometry.width),
            height: i32::from(geometry.height),
        })
    }

    fn monitor_at(&self, point: [i32; 2]) -> DesktopRect {
        let root = DesktopRect {
            x: 0,
            y: 0,
            width: i32::from(self.root_width),
            height: i32::from(self.root_height),
        };
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| {
                reply
                    .monitors
                    .into_iter()
                    .map(|monitor| DesktopRect {
                        x: i32::from(monitor.x),
                        y: i32::from(monitor.y),
                        width: i32::from(monitor.width),
                        height: i32::from(monitor.height),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        nearest_monitor(&monitors, point).unwrap_or(root)
    }

    fn click_menu(&mut self, event: &ButtonPressEvent) -> Result<()> {
        let inside = event.event_x >= 0
            && event.event_y >= 0
            && event.event_x.unsigned_abs() < self.menu_width
            && event.event_y.unsigned_abs() < MENU_HEIGHT;
        self.hide_menu()?;
        if event.detail == 1 && inside {
            (self.emit)(Signal::Quit);
        }
        Ok(())
    }

    fn hide_menu(&mut self) -> Result<()> {
        let _ungrabbed = self.conn.ungrab_pointer(CURRENT_TIME)?;
        let _unmapped = self.conn.unmap_window(self.menu)?;
        self.menu_live = false;
        self.conn.flush().context("hide tray menu")?;
        Ok(())
    }

    fn paint_icon(&mut self) -> Result<()> {
        let geometry = self.conn.get_geometry(self.icon)?.reply()?;
        let edge = geometry.width.min(geometry.height);
        let picture = match self.source {
            Some((picture, fitted)) if fitted == (edge, self.lamp) => picture,
            stale => {
                if let Some((picture, _)) = stale {
                    self.conn.render_free_picture(picture)?.check()?;
                }
                let face = self
                    .lit
                    .as_ref()
                    .filter(|_| self.lamp)
                    .unwrap_or(&self.resting);
                let picture = forge_source(&self.conn, self.screen, face.fit(edge), edge)?;
                self.source = Some((picture, (edge, self.lamp)));
                picture
            }
        };
        let _cleared = self.conn.clear_area(false, self.icon, 0, 0, 0, 0)?;
        let _painted = self.conn.render_composite(
            PictOp::OVER,
            picture,
            NONE,
            self.icon_picture,
            0,
            0,
            0,
            0,
            i16::try_from((geometry.width - edge) / 2)?,
            i16::try_from((geometry.height - edge) / 2)?,
            edge,
            edge,
        )?;
        self.conn.flush().context("paint tray icon")
    }

    fn paint_menu(&self) -> Result<()> {
        let _cleared = self.conn.clear_area(false, self.menu, 0, 0, 0, 0)?;
        let _painted = self.conn.image_text8(
            self.menu,
            self.menu_gc,
            MENU_HORIZONTAL_PADDING,
            20,
            &self.quit_label,
        )?;
        self.conn.flush().context("paint tray menu")?;
        Ok(())
    }
}

impl Drop for X11Tray {
    fn drop(&mut self) {
        self.available.store(false, Ordering::Release);
        // The private X11 connection owns every remaining server resource.
    }
}

fn forge_icon(
    conn: &RustConnection,
    screen: &Screen,
    product: ProductIdentity,
    xembed_info: Atom,
) -> Result<Window> {
    let Screen {
        root,
        root_depth: depth,
        root_visual: visual,
        ..
    } = *screen;
    let icon = conn.generate_id().context("allocate tray icon window")?;
    conn.create_window(
        depth,
        icon,
        root,
        0,
        0,
        ICON_SIZE,
        ICON_SIZE,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new()
            .background_pixmap(BackPixmap::PARENT_RELATIVE)
            .event_mask(
                EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::STRUCTURE_NOTIFY,
            ),
    )?
    .check()
    .context("create tray icon window")?;
    conn.change_property8(
        PropMode::REPLACE,
        icon,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        format!("{} tray", product.name()).as_bytes(),
    )?
    .check()
    .context("name tray icon window")?;
    conn.change_property8(
        PropMode::REPLACE,
        icon,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        format!("{0}-tray\0{0}-tray\0", product.slug()).as_bytes(),
    )?
    .check()
    .context("classify tray icon window")?;
    conn.change_property32(
        PropMode::REPLACE,
        icon,
        xembed_info,
        xembed_info,
        &[0, XEMBED_MAPPED],
    )?
    .check()
    .context("declare XEmbed mapping")?;

    Ok(icon)
}

fn forge_menu(
    conn: &RustConnection,
    screen: &Screen,
    product: ProductIdentity,
    quit_label: &str,
) -> Result<(Window, Gcontext, u16, Vec<u8>)> {
    let Screen {
        root,
        root_depth: depth,
        root_visual: visual,
        default_colormap: colormap,
        ..
    } = *screen;
    let quit_label = quit_label
        .chars()
        .map(|letter| u8::try_from(u32::from(letter)))
        .collect::<Result<Vec<_>, _>>()
        .context("X11 tray quit label must be Latin-1")?;
    ensure!(
        (1..=255).contains(&quit_label.len()),
        "X11 tray quit label must be 1 to 255 bytes"
    );
    let font = conn.generate_id().context("allocate tray menu font")?;
    conn.open_font(font, b"fixed")?
        .check()
        .context("open tray menu font")?;
    let glyphs: Vec<_> = quit_label
        .iter()
        .map(|byte| Char2b {
            byte1: 0,
            byte2: *byte,
        })
        .collect();
    let text = conn.query_text_extents(font, &glyphs)?.reply()?;
    let menu_width = MENU_MIN_WIDTH.max(
        u16::try_from(text.overall_width + 2 * i32::from(MENU_HORIZONTAL_PADDING))
            .context("X11 tray quit label too wide")?,
    );
    let menu = conn.generate_id().context("allocate tray menu window")?;
    let menu_background = alloc_color(conn, colormap, [0x1d, 0x1f, 0x21])?;
    conn.create_window(
        depth,
        menu,
        root,
        0,
        0,
        menu_width,
        MENU_HEIGHT,
        MENU_BORDER,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new()
            .override_redirect(1)
            .save_under(1)
            .background_pixel(menu_background)
            .border_pixel(alloc_color(conn, colormap, [0xc5, 0xa8, 0x6a])?)
            .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::KEY_PRESS),
    )?
    .check()
    .context("create tray menu window")?;
    conn.change_property8(
        PropMode::REPLACE,
        menu,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        format!("{} tray menu", product.name()).as_bytes(),
    )?
    .check()
    .context("name tray menu window")?;

    let menu_gc = conn
        .generate_id()
        .context("allocate tray menu graphics context")?;
    conn.create_gc(
        menu_gc,
        menu,
        &CreateGCAux::new()
            .foreground(alloc_color(conn, colormap, [0xe8, 0xdf, 0xc7])?)
            .font(font)
            .graphics_exposures(0),
    )?
    .check()
    .context("create tray menu graphics context")?;
    conn.close_font(font)?
        .check()
        .context("release tray menu font")?;

    Ok((menu, menu_gc, menu_width, quit_label))
}

/// The picture the tray window is painted through.
fn forge_target(conn: &RustConnection, screen: usize, icon: Window) -> Result<Picture> {
    let visual = conn.setup().roots[screen].root_visual;
    let formats = conn
        .render_query_pict_formats()?
        .reply()
        .context("read XRender picture formats")?;
    let icon_format = formats.screens[screen]
        .depths
        .iter()
        .flat_map(|depth| &depth.visuals)
        .find(|entry| entry.visual == visual)
        .context("XRender server has no tray window picture format")?
        .format;
    let icon_picture = conn.generate_id()?;
    conn.render_create_picture(icon_picture, icon, icon_format, &CreatePictureAux::new())?
        .check()?;
    Ok(icon_picture)
}

/// A fitted face, `edge` pixels square in straight RGBA, as a picture to paint from.
fn forge_source(conn: &RustConnection, screen: usize, rgba: Vec<u8>, edge: u16) -> Result<Picture> {
    let root = conn.setup().roots[screen].root;
    let formats = conn
        .render_query_pict_formats()?
        .reply()
        .context("read XRender picture formats")?;
    let source_format =
        argb32_format(&formats.formats).context("XRender server has no ARGB32 picture format")?;
    let source_pixmap = conn.generate_id()?;
    let source_gc = conn.generate_id()?;
    let source_picture = conn.generate_id()?;
    conn.create_pixmap(32, source_pixmap, root, edge, edge)?
        .check()?;
    conn.create_gc(source_gc, source_pixmap, &CreateGCAux::new())?
        .check()?;
    let mut premultiplied = rgba;
    for [red, green, blue, alpha] in premultiplied.as_chunks_mut::<4>().0 {
        for channel in [red, green, blue] {
            let product = u16::from(*channel) * u16::from(*alpha);
            *channel = u8::try_from((product + 127) / 255)?;
        }
    }
    let pixels = argb_bytes(
        &premultiplied,
        conn.setup().image_byte_order == ImageOrder::LSB_FIRST,
    );
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        source_pixmap,
        source_gc,
        edge,
        edge,
        0,
        0,
        0,
        32,
        &pixels,
    )?
    .check()
    .context("upload tray image")?;
    conn.render_create_picture(
        source_picture,
        source_pixmap,
        source_format,
        &CreatePictureAux::new(),
    )?
    .check()?;
    conn.free_gc(source_gc)?.check()?;
    conn.free_pixmap(source_pixmap)?.check()?;

    Ok(source_picture)
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom> {
    Ok(conn
        .intern_atom(false, name.as_bytes())?
        .reply()
        .with_context(|| format!("intern X11 atom `{name}`"))?
        .atom)
}

fn alloc_color(conn: &RustConnection, colormap: u32, [r, g, b]: [u8; 3]) -> Result<u32> {
    Ok(conn
        .alloc_color(
            colormap,
            u16::from(r) * 257,
            u16::from(g) * 257,
            u16::from(b) * 257,
        )?
        .reply()
        .context("allocate X11 tray color")?
        .pixel)
}

pub(super) struct Tray {
    available: Arc<AtomicBool>,
    worker: Option<(UnixStream, JoinHandle<()>)>,
}

impl Tray {
    pub(super) fn raise(
        spec: TraySpec,
        emit: impl Fn(Signal) + Send + Sync + 'static,
    ) -> Result<Self> {
        let available = Arc::new(AtomicBool::new(false));
        let mut tray = X11Tray::forge(spec, available.clone(), emit)?;
        let (wake, thread_wake) = UnixStream::pair().context("forge tray wake pipe")?;
        let thread = thread::Builder::new()
            .name("xembed-tray".to_owned())
            .spawn(move || {
                if let Err(error) = tray.run(&thread_wake) {
                    eprintln!("X11 tray failed: {error:#}");
                }
            })
            .context("spawn X11 tray")?;
        Ok(Self {
            available,
            worker: Some((wake, thread)),
        })
    }

    pub(super) fn set_lamp(&self, lit: bool) -> Result<()> {
        let (wake, _) = self.worker.as_ref().context("the X11 tray has ended")?;
        (&*wake)
            .write_all(&[u8::from(lit)])
            .context("tell the X11 tray of its lamp")
    }

    pub(super) fn available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some((wake, thread)) = self.worker.take() {
            drop(wake);
            let _joined = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_TOPOLOGY: [DesktopRect; 3] = [
        DesktopRect {
            x: 0,
            y: 0,
            width: 1080,
            height: 1920,
        },
        DesktopRect {
            x: 1080,
            y: 300,
            width: 1920,
            height: 1080,
        },
        DesktopRect {
            x: 3000,
            y: 0,
            width: 1080,
            height: 1920,
        },
    ];

    #[test]
    fn tray_menu_stays_on_the_icons_monitor_at_both_vertical_edges() {
        let middle = nearest_monitor(&LIVE_TOPOLOGY, [2988, 1368]);
        assert_eq!(middle, Some(LIVE_TOPOLOGY[1]));
        let origin = popup_origin(
            middle.unwrap_or(LIVE_TOPOLOGY[0]),
            DesktopRect {
                x: 2976,
                y: 1356,
                width: 24,
                height: 24,
            },
            [106, 32],
        );
        assert_eq!(origin, [2894, 1320]);

        assert_eq!(
            popup_origin(
                LIVE_TOPOLOGY[1],
                DesktopRect {
                    x: 2976,
                    y: 300,
                    width: 24,
                    height: 24,
                },
                [106, 32],
            ),
            [2894, 328]
        );
    }
}
