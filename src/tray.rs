//! Optional desktop presence. Revealing and quitting remain product decisions.

use crate::ProductIdentity;
use anyhow::{Context as _, Result, ensure};
use std::{cell::Cell, marker::PhantomData, rc::Rc};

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

/// The edges a face is drawn at.
const EDGES: [u16; 2] = [16, 24];
const CLEAR: [u8; 4] = [0; 4];
/// The ground of a lit face: Poolrooms' caution enamel.
const PLATE: [u8; 4] = [0xDA, 0x98, 0x2E, 0xFF];

/// One state of a tray entry, drawn by hand as a square master at each of 16
/// and 24 pixels. The tray shows a master pixel for pixel or in whole
/// multiples and never resamples it.
///
/// A product draws a resting face and, if it has news to announce, a lit one.
/// The tray checks what a rule can settle:
///
/// - a pixel is clear or opaque, which the master's notation already ensures;
/// - the resting face keeps its outermost ring clear and holds no plate;
/// - the lit face holds plate alone, and its outermost ring is all plate;
/// - the lit face is clear only where the resting face is inked.
///
/// The rest is for the eye, on a proof sheet over a dark and a light bar:
///
/// - the resting face reads from its opacity alone, since macOS tints it as
///   a template: parts that must stay distinct are parted by a clear seam;
/// - the lit face is the resting drawing cut through a plate that fills the
///   square, so that the entry stays recognisable while most of it changes.
pub struct TrayFace {
    /// Row-major straight RGBA, in the order of [`EDGES`].
    masters: [Vec<[u8; 4]>; 2],
}

impl TrayFace {
    /// Reads the 16 and the 24 pixel master, each a line per row and a
    /// character per pixel: `.` is clear, `!` is plate, and any other
    /// character is the opaque ink that `inks` assigns it.
    ///
    /// # Errors
    ///
    /// Returns an error for a master that is not square at its edge or that
    /// uses a character `inks` does not name.
    pub fn engrave(masters: [&str; 2], inks: &[(char, [u8; 3])]) -> Result<Self> {
        let mut engraved = [Vec::new(), Vec::new()];
        for ((master, edge), pixels) in masters.into_iter().zip(EDGES).zip(&mut engraved) {
            let edge = usize::from(edge);
            ensure!(
                master.lines().count() == edge
                    && master.lines().all(|row| row.chars().count() == edge),
                "a tray master must be {edge} rows of {edge} characters"
            );
            for mark in master.lines().flat_map(str::chars) {
                pixels.push(match mark {
                    '.' => CLEAR,
                    '!' => PLATE,
                    _ => inks
                        .iter()
                        .find(|(named, _)| *named == mark)
                        .map(|&(_, [red, green, blue])| [red, green, blue, 0xFF])
                        .with_context(|| format!("a tray master uses the unnamed ink {mark:?}"))?,
                });
            }
        }
        Ok(Self { masters: engraved })
    }

    /// The face as straight RGBA for a square panel of `edge` pixels: the
    /// master and whole multiple that cover most of it, centred, the spare
    /// pixel of an odd margin going right and below. A panel smaller than
    /// every master shows the middle of the smallest.
    fn fit(&self, edge: u16) -> Vec<u8> {
        let (master, native, scale) = self
            .masters
            .iter()
            .zip(EDGES)
            .map(|(master, native)| (master, native, edge / native))
            .filter(|&(.., scale)| scale > 0)
            .max_by_key(|&(_, native, scale)| (native * scale, native))
            .unwrap_or((&self.masters[0], EDGES[0], 1));
        let side = usize::from(native);
        let (edge, scale) = (i32::from(edge), i32::from(scale));
        let margin = (edge - i32::from(native) * scale).div_euclid(2);
        let source = move |panel: i32| {
            usize::try_from((panel - margin).div_euclid(scale))
                .ok()
                .filter(|&at| at < side)
        };
        (0..edge)
            .flat_map(|y| (0..edge).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                source(x)
                    .zip(source(y))
                    .map_or(CLEAR, |(x, y)| master[y * side + x])
            })
            .collect()
    }

    fn ring(&self) -> impl Iterator<Item = [u8; 4]> + '_ {
        self.masters.iter().zip(EDGES).flat_map(|(master, edge)| {
            let edge = usize::from(edge);
            master.iter().enumerate().filter_map(move |(at, &pixel)| {
                let (x, y) = (at % edge, at / edge);
                (x.min(y) == 0 || x.max(y) == edge - 1).then_some(pixel)
            })
        })
    }
}

/// Product-supplied presentation of the tray entry and of the fixed reveal
/// and quit actions.
pub struct TraySpec {
    pub product: ProductIdentity,
    pub resting: TrayFace,
    /// The face of the lit lamp, for a product that announces news.
    pub lit: Option<TrayFace>,
    pub reveal_label: &'static str,
    pub quit_label: &'static str,
}

/// Keeps a desktop tray entry registered until dropped.
#[must_use = "dropping the tray removes the desktop entry"]
pub struct Tray {
    registration: platform::Tray,
    /// Whether the lamp was last asked to be lit, for a tray that has one.
    lamp: Option<Cell<bool>>,
    _native_thread: PhantomData<Rc<()>>,
}

impl Tray {
    /// Raise and retain it on the native event-loop thread, resting. The
    /// callback can run off that thread: record the request before waking the
    /// host with [`NativeWake`](crate::NativeWake). The callback must not
    /// block.
    ///
    /// Primary activation requests reveal. X11's context menu offers quit
    /// and requires its label to be encodable in Latin-1 (1 to 255 bytes).
    /// The native Windows and macOS menus offer both actions. On macOS the
    /// system tints the face as a template.
    ///
    /// # Errors
    ///
    /// Returns an error when a face breaks a checked rule of [`TrayFace`] or
    /// the platform refuses the entry.
    pub fn raise(spec: TraySpec, emit: impl Fn(Signal) + Send + Sync + 'static) -> Result<Self> {
        ensure!(
            spec.resting.ring().all(|pixel| pixel == CLEAR)
                && !spec
                    .resting
                    .masters
                    .iter()
                    .flatten()
                    .any(|&pixel| pixel == PLATE),
            "a resting tray face keeps its outermost ring clear and holds no plate"
        );
        ensure!(
            spec.lit.iter().all(|lit| {
                let (lit, resting) = (lit.masters.iter(), spec.resting.masters.iter());
                lit.flatten()
                    .zip(resting.flatten())
                    .all(|(&lit, &resting)| lit == PLATE || lit == CLEAR && resting != CLEAR)
            }) && spec
                .lit
                .iter()
                .flat_map(TrayFace::ring)
                .all(|pixel| pixel == PLATE),
            "a lit tray face holds plate alone, all round its outermost ring and wherever \
             the resting face is clear"
        );
        let lamp = spec.lit.is_some().then(Cell::default);
        let registration = platform::Tray::raise(spec, emit)?;
        Ok(Self {
            registration,
            lamp,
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

    /// Light the lamp while the product has news its window may not be
    /// showing, and rest it once the news is seen. Asking for the state
    /// already asked for does nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when the tray was raised without a lit face, the
    /// platform rejects the face, or the tray has stopped serving its entry.
    pub fn set_lamp(&self, lit: bool) -> Result<()> {
        let lamp = self
            .lamp
            .as_ref()
            .context("the tray was raised without a lit face")?;
        if lamp.replace(lit) == lit {
            return Ok(());
        }
        self.registration.set_lamp(lit)
    }
}

#[cfg(test)]
mod tests {
    use super::{CLEAR, EDGES, TrayFace};

    /// What the chart holds at a place of one of its masters.
    fn charted(native: u16, x: u16, y: u16) -> [u8; 4] {
        let [native, x, y] = [native, x, y].map(|part| part.to_le_bytes()[0]);
        [native, x, y, 0xFF]
    }

    #[test]
    fn a_panel_gets_the_fullest_whole_multiple_centred_with_the_spare_pixel_last() {
        let chart = TrayFace {
            masters: EDGES.map(|native| {
                (0..native)
                    .flat_map(|y| (0..native).map(move |x| charted(native, x, y)))
                    .collect()
            }),
        };
        let shown = |edge: u16, x: u16, y: u16| {
            let fitted = chart.fit(edge);
            assert_eq!(fitted.len(), usize::from(edge).pow(2) * 4);
            let at = (usize::from(y) * usize::from(edge) + usize::from(x)) * 4;
            <[u8; 4]>::try_from(&fitted[at..at + 4]).expect("a pixel inside the panel")
        };
        for (edge, native, scale, margin) in [
            (16, 16, 1, 0),
            (19, 16, 1, 1),
            (24, 24, 1, 0),
            (36, 16, 2, 2),
            (48, 24, 2, 0),
            (64, 16, 4, 0),
        ] {
            assert_eq!(shown(edge, margin, margin), charted(native, 0, 0));
            assert_eq!(
                shown(edge, margin + native * scale - 1, margin + scale),
                charted(native, native - 1, 1)
            );
        }
        assert_eq!(shown(19, 0, 0), CLEAR);
        assert_eq!(shown(19, 17, 18), CLEAR);
        assert_eq!(shown(12, 0, 0), charted(16, 2, 2));
    }
}
