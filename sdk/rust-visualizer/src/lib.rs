//! Write a Microscope visualizer: one pure function from an `Input` and `Context`
//! to a `Drawing` made of marks (`microscope_visual_v1`).
//!
//! A mark is a shape, plus how it looks, what it stands for, or both.
//! Points are `[x, y]`, in pixels from the top left.

pub mod color;
mod context;
mod input;
mod look;
mod marks;
mod run;
mod shapes;
pub mod stats;
pub mod text;
mod theme;
pub mod ticks;
pub mod time;
pub mod value;
mod wire;
pub(crate) mod wire_spec;

pub use color::{Color, Mix, scale};
pub use context::Context;
pub use input::{Fields, Input};
pub use look::{Pixels, Stroke};
pub use marks::{Drawable, Drawing, Mark, Marks, Shape};
#[doc(hidden)]
pub use run::{answer, last_panic, reserve, run, run_on};
pub use shapes::{Anchor, Circle, Dot, Group, Image, Line, Path, Polygon, Rect, Text};
pub use theme::Theme;

/// The message in an `Err` goes on the card, for a person to read.
pub type Result<T> = std::result::Result<T, String>;

/// Exports visualizers by name. A `.views` rule picks one with `visualize "name"`,
/// and a dashboard panel picks one by name.
#[macro_export]
macro_rules! visualizers {
    ($($name:literal => $draw:path),+ $(,)?) => {
        #[cfg(target_arch = "wasm32")]
        mod __microscope_visualizer_exports {
            use super::*;

            const LIST: &str = concat!($($name, "\n"),+);

            #[used]
            #[unsafe(link_section = "microscope.visualizers")]
            static NAMES: [u8; LIST.len()] = {
                let mut a = [0; LIST.len()];
                let mut i = 0;
                while i < a.len() {
                    a[i] = LIST.as_bytes()[i];
                    i += 1;
                }
                a
            };

            #[unsafe(export_name = "reserve")]
            pub extern "C" fn __reserve(bytes: usize) -> usize {
                $crate::reserve(bytes)
            }

            #[unsafe(export_name = "draw")]
            pub extern "C" fn __draw(which: usize) -> u64 {
                $crate::answer(
                    &[$(|input, context| $crate::run($draw, input, context)),+],
                    which,
                )
            }

            #[unsafe(export_name = "last_panic")]
            pub extern "C" fn __last_panic() -> u64 {
                $crate::last_panic()
            }
        }
    };
}
