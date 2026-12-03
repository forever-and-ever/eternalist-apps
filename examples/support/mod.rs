use std::cell::RefCell;

use brass_poolrooms::{egui, water::Surface};

thread_local! {
    /// The address this atelier was last sent to and has not yet taken.
    static SUMMONS: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The address the line's Atelier last sent this bundle to, once: on the web
/// the fragment of its own location, natively its first argument that is not
/// an option. A bundle never sent anywhere finds its own way.
pub fn summons() -> Option<String> {
    SUMMONS.take()
}

pub trait Exhibit {
    const TITLE: &'static str;
    #[cfg(not(target_arch = "wasm32"))]
    const SIZE: [f64; 2];
    #[cfg(target_arch = "wasm32")]
    const CANVAS_ID: &'static str;
    #[cfg(target_arch = "wasm32")]
    const READY_MESSAGE: &'static str;

    #[cfg(all(
        feature = "egui-test",
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    type Observation: serde::Serialize + Send + 'static;

    fn ui(&mut self, ui: &mut egui::Ui, water: &mut Surface);

    #[cfg(all(
        feature = "egui-test",
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    fn observe(&self, text_edit_focused: bool) -> Self::Observation;
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub use native::run;
#[cfg(target_arch = "wasm32")]
pub use web::run;
