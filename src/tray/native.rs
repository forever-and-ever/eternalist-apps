use super::{Signal, TraySpec};
use anyhow::{Context as _, Result, ensure};
use std::sync::{Arc, Mutex, Once};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent, TrayIconId,
    menu::{Menu, MenuEvent, MenuId, MenuItem},
};

type Emit = Arc<dyn Fn(Signal) + Send + Sync>;

struct Dispatch {
    icon: TrayIconId,
    reveal: MenuId,
    quit: MenuId,
    emit: Emit,
}

static CURRENT: Mutex<Option<Dispatch>> = Mutex::new(None);
static HANDLERS: Once = Once::new();

pub(super) struct Tray(TrayIcon);

impl Tray {
    pub(super) fn raise(
        TraySpec {
            product,
            image,
            reveal_label,
            quit_label,
        }: TraySpec,
        emit: impl Fn(Signal) + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(
            CURRENT.lock().map_err(|_| poisoned())?.is_none(),
            "the process already has a desktop tray"
        );
        // The native libraries' process-wide handlers are write-once. Keep
        // only routing in them; the live registration owns the callback.
        HANDLERS.call_once(|| {
            MenuEvent::set_event_handler(Some(|event: MenuEvent| {
                dispatch(|current| {
                    if event.id() == &current.reveal {
                        Some(Signal::Reveal)
                    } else if event.id() == &current.quit {
                        Some(Signal::Quit)
                    } else {
                        None
                    }
                });
            }));
            TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
                dispatch(|current| match event {
                    TrayIconEvent::Click {
                        id,
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } if id == current.icon => Some(Signal::Reveal),
                    _ => None,
                });
            }));
        });

        let menu = Menu::new();
        let reveal = MenuItem::new(reveal_label, true, None);
        let quit = MenuItem::new(quit_label, true, None);
        menu.append_items(&[&reveal, &quit])
            .context("build tray menu")?;
        let icon = Icon::from_rgba(image.rgba, image.width.into(), image.height.into())
            .context("forge tray icon")?;
        let builder = TrayIconBuilder::new()
            .with_tooltip(product.name())
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false);
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_as_template(true);
        let icon = builder.build().context("raise tray icon")?;

        let mut current = CURRENT.lock().map_err(|_| poisoned())?;
        ensure!(current.is_none(), "the process already has a desktop tray");
        *current = Some(Dispatch {
            icon: icon.id().clone(),
            reveal: reveal.id().clone(),
            quit: quit.id().clone(),
            emit: Arc::new(emit),
        });
        Ok(Self(icon))
    }

    pub(super) fn available(&self) -> bool {
        CURRENT.lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|live| &live.icon == self.0.id())
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Ok(mut current) = CURRENT.lock() {
            let callback = current.take();
            drop(current);
            drop(callback);
        }
    }
}

fn poisoned() -> anyhow::Error {
    anyhow::anyhow!("desktop tray registration lock was poisoned")
}

fn dispatch(select: impl FnOnce(&Dispatch) -> Option<Signal>) {
    let delivery = CURRENT.lock().ok().and_then(|current| {
        let live = current.as_ref()?;
        let signal = select(live)?;
        Some((live.emit.clone(), signal))
    });
    if let Some((emit, signal)) = delivery {
        emit(signal);
    }
}
