//! Ergonomic, path-tracking view over the host's input value.

use std::rc::Rc;

use crate::Result;
use crate::value::{HostContext, Kind, Table, Value};

/// Part of the program's data, or of a query's result. It remembers where it came from,
/// so a mark can say what it shows.
#[derive(Clone)]
pub struct Input<'a> {
    held: Held<'a>,
    step: Option<Rc<Step<'a>>>,
    host: &'a HostContext<'a>,
}

#[derive(Clone)]
enum Held<'a> {
    Part(&'a Value<'a>),
    /// A row of a columnar table (zero per-row allocation until a field is read).
    TableRow {
        table: &'a Table<'a>,
        row: usize,
    },
    /// A scalar/cell materialized out of a typed array or table column.
    Made(Value<'a>),
}

struct Step<'a> {
    before: Option<Rc<Step<'a>>>,
    by: By<'a>,
}

#[derive(Clone, Copy)]
enum By<'a> {
    Name(&'a str),
    Index(usize),
}

/// A field by its name, or several fields as one point.
pub trait Fields<const N: usize> {
    fn read(self, of: &Input<'_>) -> Result<[f64; N]>;
}

impl<'a> Input<'a> {
    pub(crate) fn root(value: &'a Value<'a>, host: &'a HostContext<'a>) -> Self {
        Self {
            held: Held::Part(value),
            step: None,
            host,
        }
    }

    #[doc(hidden)]
    pub fn raw(&self) -> Value<'a> {
        match &self.held {
            Held::Part(value) => (*value).clone(),
            Held::TableRow { table, row } => table.row_record(*row),
            Held::Made(value) => value.clone(),
        }
    }

    fn raw_ref(&self) -> Option<&Value<'a>> {
        match &self.held {
            Held::Part(v) => Some(v),
            Held::Made(v) => Some(v),
            Held::TableRow { .. } => None,
        }
    }

    fn after(&self, held: Held<'a>, by: By<'a>) -> Self {
        let step = Step {
            before: self.step.clone(),
            by,
        };
        Self {
            held,
            step: Some(Rc::new(step)),
            host: self.host,
        }
    }

    /// Where this is in the input, as `bodies[3].mass`.
    pub fn path(&self) -> String {
        self.path_from(|name| Some((name.to_owned(), 0)))
            .unwrap_or_default()
    }

    /// Where this is in the program or query, if the host knows.
    pub(crate) fn origin(&self) -> Option<String> {
        self.path_from(|name| match self.host.path(name) {
            Some(path) => Some((path.to_owned(), self.host.path_offset(name))),
            None => (name == "rows" || name == "frames").then(|| (name.to_owned(), 0)),
        })
    }

    fn path_from(&self, root: impl Fn(&str) -> Option<(String, usize)>) -> Option<String> {
        let mut steps = Vec::new();
        let mut next = self.step.as_ref();
        while let Some(step) = next {
            steps.push(step.by);
            next = step.before.as_ref();
        }
        let Some(By::Name(first)) = steps.pop() else {
            return None;
        };
        let (mut path, mut first_offset) = root(first)?;
        for by in steps.iter().rev() {
            match by {
                By::Index(i) => {
                    let idx = i + first_offset;
                    first_offset = 0;
                    path += &format!("[{idx}]");
                }
                By::Name(name) if path.is_empty() => {
                    first_offset = 0;
                    path += name;
                }
                By::Name(name) => {
                    first_offset = 0;
                    path += &format!(".{name}");
                }
            }
        }
        Some(path)
    }

    fn should(&self, name: &str, be: &str) -> String {
        let path = self.path();
        let keys: Option<Vec<&str>> = match &self.held {
            Held::Part(Value::Record(members)) | Held::Made(Value::Record(members)) => {
                Some(members.iter().map(|(k, _)| *k).collect())
            }
            Held::TableRow { table, .. } => Some(table.columns.iter().map(|c| c.name).collect()),
            _ => None,
        };
        let Some(keys) = keys else {
            return format!("`{path}` has no fields, so no `{name}`");
        };
        if !keys.contains(&name) {
            let known: Vec<_> = keys.iter().take(12).map(|k| format!("`{k}`")).collect();
            let more = if keys.len() > known.len() {
                ", …"
            } else {
                ""
            };
            let (what, has) = if path.is_empty() {
                ("the input".to_owned(), "it has")
            } else {
                (format!("`{path}`"), "it has")
            };
            return format!("{what} has no `{name}`: {has} {}{more}", known.join(", "));
        }
        let dot = if path.is_empty() { "" } else { "." };
        format!("`{path}{dot}{name}` should be {be}")
    }

    /// A field, if it is there and not null.
    pub fn get(&self, name: &str) -> Option<Input<'a>> {
        match &self.held {
            Held::Part(Value::Record(members)) => {
                let (key, value) = members.iter().find(|(k, _)| *k == name)?;
                (!matches!(value, Value::Null))
                    .then(|| self.after(Held::Part(value), By::Name(key)))
            }
            Held::Made(Value::Record(members)) => {
                let (key, value) = members.iter().find(|(k, _)| *k == name)?;
                (!matches!(value, Value::Null))
                    .then(|| self.after(Held::Made(value.clone()), By::Name(key)))
            }
            Held::TableRow { table, row } => {
                let col = table.column(name)?;
                let cell = col.data.cell(*row);
                (!matches!(cell, Value::Null))
                    .then(|| self.after(Held::Made(cell), By::Name(col.name)))
            }
            _ => None,
        }
    }

    /// An element of a list, typed array, or columnar table.
    pub fn at(&self, i: usize) -> Option<Input<'a>> {
        let held = match &self.held {
            Held::Part(Value::List(items)) => Held::Part(items.get(i)?),
            Held::Part(Value::Array(a)) if i < a.len() => Held::Made(a.at(i)),
            Held::Part(Value::Table(table)) if i < table.row_count => {
                Held::TableRow { table, row: i }
            }
            Held::Made(Value::List(items)) => Held::Made(items.get(i)?.clone()),
            Held::Made(Value::Array(a)) if i < a.len() => Held::Made(a.at(i)),
            Held::Made(Value::Table(t)) if i < t.row_count => Held::Made(t.row_record(i)),
            _ => return None,
        };
        Some(self.after(held, By::Index(i)))
    }

    pub fn len(&self) -> Option<usize> {
        match &self.held {
            Held::Part(v) => v.count(),
            Held::Made(v) => v.count(),
            Held::TableRow { .. } => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len().unwrap_or(0) == 0
    }

    pub fn each(&self) -> impl Iterator<Item = Input<'a>> + '_ {
        (0..self.len().unwrap_or(0)).filter_map(|i| self.at(i))
    }

    pub fn list(&self, name: &str) -> Result<Vec<Input<'a>>> {
        let all = self.get(name).filter(|v| v.len().is_some());
        let all = all.ok_or_else(|| self.should(name, "a list"))?;
        Ok(all.each().collect())
    }

    pub fn number(&self, name: &str) -> Result<f64> {
        let found = self
            .get(name)
            .and_then(|v| v.raw_ref().and_then(Value::number));
        found.ok_or_else(|| self.should(name, "a number"))
    }

    pub fn number_or(&self, name: &str, otherwise: f64) -> Result<f64> {
        self.get(name).map_or(Ok(otherwise), |_| self.number(name))
    }

    pub fn whole(&self, name: &str) -> Result<usize> {
        let found = self
            .get(name)
            .and_then(|v| v.raw_ref().and_then(Value::whole)?.try_into().ok());
        found.ok_or_else(|| self.should(name, "a whole number from 0"))
    }

    pub fn integer(&self, name: &str) -> Result<i128> {
        let found = self
            .get(name)
            .and_then(|v| v.raw_ref().and_then(Value::whole));
        found.ok_or_else(|| self.should(name, "a whole number"))
    }

    pub fn text(&self, name: &str) -> Result<&'a str> {
        let found = self
            .get(name)
            .and_then(|v| v.raw_ref().and_then(Value::as_str));
        found.ok_or_else(|| self.should(name, "text"))
    }

    pub fn text_or(&self, name: &str, otherwise: &'a str) -> Result<&'a str> {
        self.get(name).map_or(Ok(otherwise), |_| self.text(name))
    }

    pub fn flag(&self, name: &str) -> Result<bool> {
        match self.get(name).as_ref().and_then(Input::raw_ref) {
            Some(Value::Bool(flag)) => Ok(*flag),
            _ => Err(self.should(name, "true or false")),
        }
    }

    pub fn flag_or(&self, name: &str, otherwise: bool) -> Result<bool> {
        self.get(name).map_or(Ok(otherwise), |_| self.flag(name))
    }

    pub fn point<const N: usize>(&self, fields: impl Fields<N>) -> Result<[f64; N]> {
        fields.read(self)
    }

    /// The element of `list` that a field numbers. `None` if negative or missing; error if out of bounds.
    pub fn lookup<'l, T>(&self, name: &str, list: &'l [T]) -> Result<Option<&'l T>> {
        let Some(found) = self.get(name) else {
            return Ok(None);
        };
        let i = found
            .raw_ref()
            .and_then(Value::whole)
            .ok_or_else(|| self.should(name, "a whole number"))?;
        if i < 0 {
            return Ok(None);
        }
        let found = usize::try_from(i).ok().and_then(|i| list.get(i));
        let past = || self.should(name, &format!("less than {}, and is {i}", list.len()));
        found.map(Some).ok_or_else(past)
    }

    pub fn numbers(&self, name: &str) -> Result<Vec<f64>> {
        self.list(name)?
            .into_iter()
            .map(|v| v.as_number())
            .collect()
    }

    pub fn bytes(&self, name: &str) -> Result<&'a [u8]> {
        match self.get(name).map(|v| v.held) {
            Some(Held::Part(Value::Array(array)))
                if matches!(array.kind, Kind::U8 | Kind::U8Clamped) =>
            {
                Ok(array.bytes)
            }
            Some(Held::Made(Value::Array(array)))
                if matches!(array.kind, Kind::U8 | Kind::U8Clamped) =>
            {
                Ok(array.bytes)
            }
            _ => Err(self.should(name, "bytes, as `bytes(pointer, size)`")),
        }
    }

    /// Reads an enum field as `(Option<enumerator_name>, underlying_value)`.
    pub fn enum_of(&self, name: &str) -> Result<(Option<&'a str>, Input<'a>)> {
        let field = self.get(name).ok_or_else(|| self.should(name, "an enum"))?;
        field.as_enum().map_err(|_| self.should(name, "an enum"))
    }

    /// Reads this value as an enum `(Option<name>, value)`.
    pub fn as_enum(&self) -> Result<(Option<&'a str>, Input<'a>)> {
        match &self.held {
            Held::Part(Value::Enum { name, value }) => {
                Ok((*name, self.after(Held::Part(value), By::Name("value"))))
            }
            Held::Made(Value::Enum { name, value }) => Ok((
                *name,
                self.after(Held::Made((**value).clone()), By::Name("value")),
            )),
            Held::Part(Value::Record(_)) | Held::Made(Value::Record(_)) => {
                let value = self
                    .get("value")
                    .ok_or_else(|| format!("`{}` should be an enum", self.path()))?;
                let name = self.get("name").and_then(|v| v.as_text().ok());
                Ok((name, value))
            }
            _ => Err(format!("`{}` should be an enum", self.path())),
        }
    }

    /// Reads a sum/tagged-union variant field as `(variant_name, Option<payload>)`.
    pub fn variant(&self, name: &str) -> Result<(&'a str, Option<Input<'a>>)> {
        let field = self
            .get(name)
            .ok_or_else(|| self.should(name, "a variant"))?;
        field
            .as_variant()
            .map_err(|_| self.should(name, "a variant"))
    }

    /// Reads this value as a sum/tagged-union variant `(variant_name, Option<payload>)`.
    pub fn as_variant(&self) -> Result<(&'a str, Option<Input<'a>>)> {
        match &self.held {
            Held::Part(Value::Enum {
                name: Some(variant),
                value,
            }) => {
                let payload = (!matches!(**value, Value::Null))
                    .then(|| self.after(Held::Part(value), By::Name(variant)));
                Ok((*variant, payload))
            }
            Held::Made(Value::Enum {
                name: Some(variant),
                value,
            }) => {
                let payload = (!matches!(**value, Value::Null))
                    .then(|| self.after(Held::Made((**value).clone()), By::Name(variant)));
                Ok((*variant, payload))
            }
            Held::Part(Value::Record(_)) | Held::Made(Value::Record(_)) => {
                let variant = self
                    .text("variant")
                    .map_err(|_| format!("`{}` should be a variant", self.path()))?;
                Ok((variant, self.get("value")))
            }
            _ => Err(format!("`{}` should be a variant", self.path())),
        }
    }

    /// Reads a map (or list of `[key, value]` pairs, or record) field as `(key, value)` pairs.
    pub fn entries(&self, name: &str) -> Result<Vec<(Input<'a>, Input<'a>)>> {
        let field = self.get(name).ok_or_else(|| self.should(name, "a map"))?;
        field.as_entries().map_err(|_| self.should(name, "a map"))
    }

    /// Reads this value as `(key, value)` pairs.
    pub fn as_entries(&self) -> Result<Vec<(Input<'a>, Input<'a>)>> {
        match &self.held {
            Held::Part(Value::Map(pairs)) => Ok(pairs
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let row = self.after(Held::Part(v), By::Index(i));
                    (self.after(Held::Part(k), By::Index(i)), row)
                })
                .collect()),
            Held::Made(Value::Map(pairs)) => Ok(pairs
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    (
                        self.after(Held::Made(k.clone()), By::Index(i)),
                        self.after(Held::Made(v.clone()), By::Index(i)),
                    )
                })
                .collect()),
            Held::Part(Value::Record(members)) => Ok(members
                .iter()
                .map(|(k, v)| {
                    (
                        self.after(Held::Made(Value::Str(k)), By::Name(k)),
                        self.after(Held::Part(v), By::Name(k)),
                    )
                })
                .collect()),
            Held::Made(Value::Record(members)) => Ok(members
                .iter()
                .map(|(k, v)| {
                    (
                        self.after(Held::Made(Value::Str(k)), By::Name(k)),
                        self.after(Held::Made(v.clone()), By::Name(k)),
                    )
                })
                .collect()),
            Held::Part(Value::List(items)) => items
                .iter()
                .enumerate()
                .map(|(i, item)| match item {
                    Value::List(pair) if pair.len() == 2 => Ok((
                        self.after(Held::Part(&pair[0]), By::Index(i)),
                        self.after(Held::Part(&pair[1]), By::Index(i)),
                    )),
                    _ => Err(format!("`{}` should be a map", self.path())),
                })
                .collect(),
            _ => Err(format!("`{}` should be a map", self.path())),
        }
    }

    pub fn as_number(&self) -> Result<f64> {
        self.raw_ref()
            .and_then(Value::number)
            .ok_or_else(|| format!("`{}` should be a number", self.path()))
    }

    pub fn as_integer(&self) -> Result<i128> {
        self.raw_ref()
            .and_then(Value::whole)
            .ok_or_else(|| format!("`{}` should be a whole number", self.path()))
    }

    pub fn as_whole(&self) -> Result<usize> {
        self.raw_ref()
            .and_then(Value::whole)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("`{}` should be a whole number from 0", self.path()))
    }

    pub fn as_text(&self) -> Result<&'a str> {
        self.raw_ref()
            .and_then(Value::as_str)
            .ok_or_else(|| format!("`{}` should be text", self.path()))
    }
}

impl<const N: usize> Fields<N> for [&str; N] {
    fn read(self, of: &Input<'_>) -> Result<[f64; N]> {
        let mut point = [0.0; N];
        for (slot, name) in point.iter_mut().zip(self) {
            *slot = of.number(name)?;
        }
        Ok(point)
    }
}

impl<const N: usize> Fields<N> for &str {
    fn read(self, of: &Input<'_>) -> Result<[f64; N]> {
        let numbers = of.get(self).and_then(|field| match &field.held {
            Held::Part(Value::Record(members)) | Held::Made(Value::Record(members)) => {
                members.iter().map(|(_, v)| v.number()).collect()
            }
            _ => field
                .each()
                .map(|v| v.raw_ref().and_then(Value::number))
                .collect::<Option<Vec<f64>>>(),
        });
        let point = numbers.and_then(|all| <[f64; N]>::try_from(all).ok());
        point.ok_or_else(|| of.should(self, &format!("{N} numbers")))
    }
}
