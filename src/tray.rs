//! Optional desktop presence. Revealing and quitting remain product decisions.

use crate::ProductIdentity;
use anyhow::{Result, ensure};
use std::{marker::PhantomData, rc::Rc};

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[path = "tray/native.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "tray/x11.rs"]
mod platform;

/// A request from the desktop tray, not an action already taken by the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signal {
    Reveal,
    Quit,
}

/// A bounded tray raster with straight (not premultiplied) RGBA pixels,
/// stored left-to-right and top-to-bottom.
pub struct TrayImage {
    rgba: Vec<u8>,
    width: u16,
    height: u16,
}

impl TrayImage {
    /// Each dimension must be in 1..=255 and the payload must contain exactly
    /// four bytes per pixel.
    pub fn from_rgba(rgba: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        ensure!(
            (1..=255).contains(&width) && (1..=255).contains(&height),
            "tray image dimensions must be in 1..=255; got {width}x{height}"
        );
        let width = u16::try_from(width)?;
        let height = u16::try_from(height)?;
        ensure!(
            rgba.len() == usize::from(width) * usize::from(height) * 4,
            "invalid payload size for {width}x{height} RGBA tray image"
        );
        Ok(Self {
            rgba,
            width,
            height,
        })
    }
}

/// Product-supplied presentation of the fixed reveal and quit actions.
pub struct TraySpec {
    pub product: ProductIdentity,
    pub image: TrayImage,
    pub reveal_label: &'static str,
    pub quit_label: &'static str,
}

/// Keeps a desktop tray entry registered until dropped.
#[must_use = "dropping the tray removes the desktop entry"]
pub struct Tray {
    registration: platform::Tray,
    _native_thread: PhantomData<Rc<()>>,
}

impl Tray {
    /// Raise and retain it on the native event-loop thread. The callback can
    /// run off that thread: record the request before waking the host with
    /// [`NativeWake`](crate::NativeWake). The callback must not block.
    ///
    /// Primary activation requests reveal. X11's context menu offers quit
    /// and requires its label to be encodable in Latin-1 (1 to 255 bytes).
    /// The native Windows and macOS menus offer both actions. On macOS the
    /// system tints the image as a template.
    pub fn raise(spec: TraySpec, emit: impl Fn(Signal) + Send + Sync + 'static) -> Result<Self> {
        let registration = platform::Tray::raise(spec, emit)?;
        Ok(Self {
            registration,
            _native_thread: PhantomData,
        })
    }

    /// Whether the native tray entry has an active registration. X11 can
    /// acquire and lose its tray manager during the handle's lifetime.
    /// Consult this at the point of a policy decision; it neither guarantees
    /// window concealment nor enables it.
    #[must_use]
    pub fn available(&self) -> bool {
        self.registration.available()
    }
}
