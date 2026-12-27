//! Host context passed alongside the input: viewport size, theme, previous stop,
//! interactive controls, shared selection, and time zones.

use std::{cell::RefCell, ops::RangeInclusive};

use crate::time::Zones;
use crate::value::{HostContext, Value};
use crate::{Input, Theme};

/// What the host tells a visualizer, apart from its input.
pub struct Context<'a> {
    /// Available width in pixels.
    pub width: u32,
    /// Available height in pixels. A drawing taller than this scrolls.
    pub height: u32,
    pub theme: Theme,
    /// The same input at the stop before, if there was one.
    pub previous: Option<Input<'a>>,
    host: &'a HostContext<'a>,
    state: Option<&'a Value<'a>>,
    pub(crate) asked: RefCell<Asked>,
}

#[derive(Default)]
pub(crate) struct Asked {
    pub controls: Vec<(String, Control)>,
    pub wrong: Option<String>,
}

#[derive(Clone, PartialEq)]
pub(crate) enum Control {
    Slider {
        least: f64,
        most: f64,
        now: f64,
    },
    Toggle {
        now: bool,
    },
    Choice {
        options: Vec<&'static str>,
        now: usize,
    },
}

impl<'a> Context<'a> {
    pub(crate) fn new(host: &'a HostContext<'a>, state: Option<&'a Value<'a>>) -> Self {
        let state_height = state.and_then(|s| s.get("height")).and_then(Value::number);
        Self {
            width: host.width.round().max(1.0) as u32,
            height: state_height.unwrap_or(host.height).round().max(1.0) as u32,
            theme: Theme::of(host),
            previous: host.previous.as_ref().map(|v| Input::root(v, host)),
            host,
            state,
            asked: RefCell::default(),
        }
    }

    pub fn zones(&self) -> &Zones<'a> {
        &self.host.zones
    }

    #[doc(hidden)]
    pub fn host(&self) -> &'a HostContext<'a> {
        self.host
    }

    fn held(&self, name: &str) -> Option<&'a Value<'a>> {
        self.state?.get("controls")?.get(name)
    }

    fn ask(&self, name: &str, control: Control) {
        let mut asked = self.asked.borrow_mut();
        match asked.controls.iter().find(|(known, _)| known == name) {
            Some((_, known)) if *known == control => {}
            Some(_) => {
                let why = format!("two different controls are called \"{name}\"");
                asked.wrong.get_or_insert(why);
            }
            None => asked.controls.push((name.to_owned(), control)),
        }
    }

    fn within(&self, name: &str, range: RangeInclusive<f64>, start: f64) -> [f64; 3] {
        let (least, most) = range.into_inner();
        if !(least.is_finite() && most.is_finite() && (least..=most).contains(&start)) {
            let why = format!("\"{name}\" starts at {start}, and runs from {least} to {most}");
            self.asked.borrow_mut().wrong.get_or_insert(why);
            return [0.0, 1.0, 0.0];
        }
        let now = self
            .held(name)
            .and_then(Value::number)
            .filter(|v| v.is_finite())
            .unwrap_or(start);
        [least, most, now.clamp(least, most)]
    }

    pub fn slider(&self, name: &str, range: RangeInclusive<f64>, start: f64) -> f64 {
        let [least, most, now] = self.within(name, range, start);
        if least < most {
            self.ask(name, Control::Slider { least, most, now });
        }
        now
    }

    pub fn toggle(&self, name: &str, start: bool) -> bool {
        let now = match self.held(name) {
            Some(Value::Bool(now)) => *now,
            _ => start,
        };
        self.ask(name, Control::Toggle { now });
        now
    }

    pub fn choice<const N: usize>(&self, name: &str, options: [&'static str; N]) -> &'static str {
        const { assert!(N > 0, "a choice needs an option") };
        let held = self.held(name).and_then(Value::as_str);
        let now = options.iter().position(|o| Some(*o) == held).unwrap_or(0);
        self.ask(
            name,
            Control::Choice {
                options: options.to_vec(),
                now,
            },
        );
        options[now]
    }

    /// Whether the user has picked this value, here or in another drawing of it.
    pub fn selected(&self, value: &Input<'_>) -> bool {
        let picked = self
            .state
            .and_then(|state| state.get("selected"))
            .and_then(Value::as_str);
        picked.is_some() && value.origin().as_deref() == picked
    }
}
