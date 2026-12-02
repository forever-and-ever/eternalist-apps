use super::instance::LaunchActivation;
use anyhow::{Context as _, Result};
use wayland_client::{
    Connection as WaylandConnection, Dispatch, Proxy as _, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    globals::{BindError, GlobalListContents, registry_queue_init},
    protocol::{
        wl_registry::{self, WlRegistry},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
use winit::{
    raw_window_handle::{
        HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
    },
    window::Window,
};
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, PropMode,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

pub(super) struct Target(Option<Surface>);

enum Surface {
    X11(Box<X11>),
    Wayland(Wayland),
}

struct X11 {
    connection: RustConnection,
    root: u32,
    window: u32,
    active_window: Atom,
    startup_id: Atom,
    startup_begin: Atom,
    startup_continue: Atom,
}

struct Wayland {
    connection: WaylandConnection,
    surface: WlSurface,
    activation: XdgActivationV1,
}

impl Dispatch<WlRegistry, GlobalListContents> for Wayland {
    fn event(
        _state: &mut Self,
        _registry: &WlRegistry,
        _event: wl_registry::Event,
        _globals: &GlobalListContents,
        _connection: &WaylandConnection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(Wayland: XdgActivationV1);

impl Target {
    pub(super) fn bind(window: &Window, enabled: bool) -> Self {
        let surface = if enabled {
            match Surface::bind(window) {
                Ok(surface) => surface,
                Err(error) => {
                    tracing::warn!(%error, "could not bind desktop window activation");
                    None
                }
            }
        } else {
            None
        };
        Self(surface)
    }

    pub(super) fn present(&self, window: &Window, launch: &LaunchActivation) {
        let result = match &self.0 {
            Some(Surface::X11(target)) if !launch.x11.is_empty() => target.present(&launch.x11),
            Some(Surface::Wayland(target)) if !launch.wayland.is_empty() => {
                target.present(&launch.wayland)
            }
            _ => {
                window.focus_window();
                return;
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, "could not use the launcher's activation token");
            window.focus_window();
        }
    }
}

impl Surface {
    fn bind(window: &Window) -> Result<Option<Self>> {
        let surface = match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(handle) => Some(Self::X11(Box::new(X11::bind(u32::try_from(
                handle.window,
            )?)?))),
            RawWindowHandle::Xcb(handle) => {
                Some(Self::X11(Box::new(X11::bind(handle.window.get())?)))
            }
            RawWindowHandle::Wayland(surface) => {
                let RawDisplayHandle::Wayland(display) = window.display_handle()?.as_raw() else {
                    return Ok(None);
                };
                Wayland::bind(window, display, surface)?.map(Self::Wayland)
            }
            _ => None,
        };
        Ok(surface)
    }
}

impl X11 {
    fn bind(window: u32) -> Result<Self> {
        let (connection, _) = x11rb::connect(None)?;
        let root = connection.get_geometry(window)?.reply()?.root;
        let active_window = connection.intern_atom(false, b"_NET_ACTIVE_WINDOW")?;
        let startup_id = connection.intern_atom(false, b"_NET_STARTUP_ID")?;
        let startup_begin = connection.intern_atom(false, b"_NET_STARTUP_INFO_BEGIN")?;
        let startup_continue = connection.intern_atom(false, b"_NET_STARTUP_INFO")?;
        Ok(Self {
            root,
            window,
            active_window: active_window.reply()?.atom,
            startup_id: startup_id.reply()?.atom,
            startup_begin: startup_begin.reply()?.atom,
            startup_continue: startup_continue.reply()?.atom,
            connection,
        })
    }

    fn present(&self, token: &str) -> Result<()> {
        let timestamp = token
            .rsplit_once("_TIME")
            .and_then(|(_, timestamp)| timestamp.parse::<u32>().ok())
            .unwrap_or(x11rb::CURRENT_TIME);
        let conn = &self.connection;
        conn.change_property8(
            PropMode::REPLACE,
            self.window,
            self.startup_id,
            AtomEnum::STRING,
            token.as_bytes(),
        )?;
        conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, self.window, self.active_window, [1, timestamp, 0, 0, 0]),
        )?;

        let mut completion = b"remove: ID=\"".to_vec();
        for byte in token.bytes() {
            if matches!(byte, b'\\' | b'"') {
                completion.push(b'\\');
            }
            completion.push(byte);
        }
        completion.extend_from_slice(b"\"\0");
        let mut kind = self.startup_begin;
        for chunk in completion.chunks(20) {
            let mut data = [0; 20];
            data[..chunk.len()].copy_from_slice(chunk);
            conn.send_event(
                false,
                self.root,
                EventMask::PROPERTY_CHANGE,
                ClientMessageEvent::new(8, self.window, kind, data),
            )?;
            kind = self.startup_continue;
        }
        conn.flush()?;
        Ok(())
    }
}

impl Wayland {
    #[allow(
        unsafe_code,
        reason = "xdg-activation must address the existing winit surface on its own display"
    )]
    fn bind(
        _window: &Window,
        display: winit::raw_window_handle::WaylandDisplayHandle,
        surface: winit::raw_window_handle::WaylandWindowHandle,
    ) -> Result<Option<Self>> {
        // Both handles borrow the live Window. Rig drops Target before that
        // Window; the foreign backend owns neither winit object.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }?;
        let connection = WaylandConnection::from_backend(backend);
        let surface = WlSurface::from_id(&connection, id)?;
        let (globals, queue) = registry_queue_init::<Self>(&connection)?;
        let activation = match globals.bind(&queue.handle(), 1..=1, ()) {
            Ok(activation) => activation,
            Err(BindError::NotPresent) => return Ok(None),
            Err(error) => return Err(error).context("bind xdg_activation_v1"),
        };
        Ok(Some(Self {
            connection,
            surface,
            activation,
        }))
    }

    fn present(&self, token: &str) -> Result<()> {
        self.activation.activate(token.to_owned(), &self.surface);
        self.connection.flush()?;
        Ok(())
    }
}

impl Drop for Wayland {
    fn drop(&mut self) {
        self.activation.destroy();
        let _ = self.connection.flush();
    }
}
