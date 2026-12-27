use std::sync::Arc;

use super::{
    Dict, MAX_INT_DIGITS, Object, SUMMARY_DEPTH, SUMMARY_ITEMS, SUMMARY_OBJECTS, Summary, Values,
    note,
};
use crate::runtime::instances;
use crate::runtime::objects::Problem;
use crate::runtime::text;
use microscope_core::VirtualAddress;

impl Values<'_, '_> {
    pub(in crate::runtime) fn type_name(object: &Object) -> (Option<Arc<str>>, Arc<str>) {
        let builtin = |name: &str| (Some(Arc::from("builtins")), Arc::from(name));
        match object {
            Object::Nothing => builtin("NoneType"),
            Object::Bool(_) => builtin("bool"),
            Object::Int { .. } | Object::LargeInt { .. } => builtin("int"),
            Object::Float(_) => builtin("float"),
            Object::Str { .. } => builtin("str"),
            Object::Bytes { .. } => builtin("bytes"),
            Object::List { .. } => builtin("list"),
            Object::Tuple { .. } => builtin("tuple"),
            Object::Dict(_) => builtin("dict"),
            Object::Set { frozen: false, .. } => builtin("set"),
            Object::Set { frozen: true, .. } => builtin("frozenset"),
            Object::Module { .. } => builtin("module"),
            Object::Function { .. } => builtin("function"),
            Object::Builtin { .. } => builtin("builtin_function_or_method"),
            Object::Code { .. } => builtin("code"),
            Object::Class { meta: class, .. }
            | Object::Library { class, .. }
            | Object::Instance { class, .. } => (class.module.clone(), Arc::clone(&class.name)),
        }
    }

    pub(in crate::runtime) fn summary(&self, address: VirtualAddress) -> Arc<str> {
        let mut summary = Summary {
            objects: 1,
            within: vec![address],
            problem: None,
        };

        self.object(address).map_or_else(
            |_| format!("<unreadable object at {address:#x}>").into(),
            |object| self.text(address, &object, 0, &mut summary).into(),
        )
    }

    pub(super) fn text(
        &self,
        address: VirtualAddress,
        object: &Object,
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        match object {
            Object::Nothing => "None".to_owned(),
            Object::Bool(true) => "True".to_owned(),
            Object::Bool(false) => "False".to_owned(),
            Object::Int { negative, digits } => text::int(*negative, digits, self.shift()),
            Object::LargeInt { digits } => {
                let shift = self.shift();
                note(
                    summary,
                    format!(
                        "an int of more than {MAX_INT_DIGITS} {shift}-bit digits is shown by its \
                         size"
                    ),
                );
                format!("<int of {digits} {shift}-bit digits>")
            }
            Object::Float(value) => text::float(*value),
            Object::Str { points, length } => {
                let mut text = text::string(points);
                if *length > points.len() as u64 {
                    note(
                        summary,
                        format!("a str shows {} of its {length} characters", points.len()),
                    );
                    text.push_str("...");
                }

                text
            }
            Object::Bytes { contents, length } => {
                let mut text = text::bytes(contents);
                if *length > contents.len() as u64 {
                    note(
                        summary,
                        format!("a bytes shows {} of its {length} bytes", contents.len()),
                    );
                    text.push_str("...");
                }

                text
            }
            Object::List { items, length } => {
                self.sequence(*items, *length, ("[", "]"), depth, summary)
            }
            Object::Tuple { items, length } => {
                self.sequence(*items, *length, ("(", ")"), depth, summary)
            }
            Object::Dict(dict) => self.dict_text(*dict, depth, summary),
            Object::Set {
                frozen,
                table,
                mask,
                used,
            } => self.set_text(address, (*table, *mask, *used), *frozen, depth, summary),
            Object::Class { this, .. } => format!("<class '{}'>", this.qualified()),
            Object::Module { dict } => self.module_text(address, *dict, summary),
            Object::Function { name } => format!("<function {name} at {address:#x}>"),
            Object::Builtin { name, bound: None } => format!("<built-in function {name}>"),
            Object::Builtin {
                name,
                bound: Some((ty, bound)),
            } => format!("<built-in method {name} of {ty} object at {bound:#x}>"),
            Object::Code { name, file, line } => {
                format!("<code object {name} at {address:#x}, file \"{file}\", line {line}>")
            }
            Object::Library {
                class, name, value, ..
            } => self.library_text(class, name, value, depth, summary),
            Object::Instance {
                class,
                base: Some(base),
            } => {
                if let Object::Tuple { items, length } = &**base
                    && let Some(fields) =
                        crate::runtime::stdlib::namedtuple_fields(self, class, *length)
                {
                    return crate::runtime::stdlib::namedtuple_text(
                        self, class, *items, &fields, depth, summary,
                    );
                }
                self.text(address, base, depth, summary)
            }
            Object::Instance { class, base: None } => {
                if let Some(path) = crate::runtime::stdlib::path_summary(self, address, class) {
                    return path;
                }
                format!("<{} object at {address:#x}>", class.qualified())
            }
        }
    }

    pub(in crate::runtime) fn item_text(
        &self,
        address: VirtualAddress,
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        if summary.objects >= SUMMARY_OBJECTS {
            note(
                summary,
                format!("a summary shows {SUMMARY_OBJECTS} objects"),
            );
            return "...".to_owned();
        }

        summary.objects += 1;
        let object = match self.object(address) {
            Ok(object) => object,
            Err(problem) => {
                note(summary, problem.to_string());
                return format!("<unreadable object at {address:#x}>");
            }
        };

        let held = match &object {
            Object::Instance {
                base: Some(base), ..
            } => base,
            object => object,
        };
        let container = match held {
            Object::List { .. } | Object::Tuple { .. } | Object::Dict(_) | Object::Set { .. } => {
                true
            }
            Object::Library { value, .. } => value.contains(),
            _ => false,
        };
        if !container {
            return self.text(address, &object, depth, summary);
        }

        if summary.within.contains(&address) {
            return match held {
                Object::List { .. } => "[...]".to_owned(),
                Object::Dict(_) => "{...}".to_owned(),
                Object::Library { name, value, .. } => {
                    self.recurring_library_text(name, value, depth, summary)
                }
                _ => "...".to_owned(),
            };
        }

        if depth >= SUMMARY_DEPTH {
            note(
                summary,
                format!("a summary nests {SUMMARY_DEPTH} containers deep"),
            );
            return "...".to_owned();
        }

        summary.within.push(address);
        let text = self.text(address, &object, depth, summary);
        let left = summary.within.pop();
        debug_assert_eq!(left, Some(address), "a summary left a container unbalanced");
        text
    }

    fn sequence(
        &self,
        items: VirtualAddress,
        length: u64,
        brackets: (&str, &str),
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        let items = self.items(items, 0, length.min(SUMMARY_ITEMS));
        self.listed(items, length, brackets, depth, summary)
    }

    pub(in crate::runtime) fn listed(
        &self,
        items: Result<Vec<VirtualAddress>, Problem>,
        length: u64,
        (open, close): (&str, &str),
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        let shown = length.min(SUMMARY_ITEMS);
        let (mut texts, whole) = match items {
            Ok(items) => self.until_spent(&items, summary, |item, summary| {
                self.item_text(item, depth + 1, summary)
            }),
            Err(problem) => {
                note(summary, problem.to_string());
                (Vec::new(), false)
            }
        };

        if !whole {
            texts.push("...".to_owned());
        } else if shown < length {
            note(
                summary,
                format!("a summary shows {SUMMARY_ITEMS} items of each container"),
            );
            texts.push("...".to_owned());
        }

        let mut text = format!("{open}{}", texts.join(", "));
        if whole && open == "(" && length == 1 {
            text.push(',');
        }

        text.push_str(close);
        text
    }

    pub(in crate::runtime) fn dict_text(
        &self,
        dict: Dict,
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        let mut pairs = Vec::new();
        let read = self.entries(dict, 0..SUMMARY_ITEMS, |entry| {
            pairs.push((entry.key, entry.value));
            Ok(())
        });

        self.pairs_text((&pairs, read), dict.length, depth, summary)
    }

    pub(in crate::runtime) fn pairs_text(
        &self,
        (pairs, read): (&[(VirtualAddress, VirtualAddress)], Result<(), Problem>),
        length: u64,
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        let (mut texts, whole) = self.until_spent(pairs, summary, |(key, value), summary| {
            let key = self.item_text(key, depth + 1, summary);
            let value = self.item_text(value, depth + 1, summary);
            format!("{key}: {value}")
        });
        if let Err(problem) = read {
            note(summary, problem.to_string());
            texts.push("...".to_owned());
        } else if !whole {
            texts.push("...".to_owned());
        } else if length > SUMMARY_ITEMS {
            note(
                summary,
                format!("a summary shows {SUMMARY_ITEMS} items of each container"),
            );
            texts.push("...".to_owned());
        }

        format!("{{{}}}", texts.join(", "))
    }

    fn set_text(
        &self,
        address: VirtualAddress,
        (table, mask, used): (VirtualAddress, u64, u64),
        frozen: bool,
        depth: usize,
        summary: &mut Summary,
    ) -> String {
        let (open, close) = if frozen {
            ("frozenset({", "})")
        } else {
            ("{", "}")
        };
        if used == 0 {
            return if frozen { "frozenset()" } else { "set()" }.to_owned();
        }

        let mut items = Vec::new();
        let read = self.set_items(address, table, mask, used, 0..SUMMARY_ITEMS, |item| {
            items.push(item);
            Ok(())
        });

        let (mut texts, whole) = self.until_spent(&items, summary, |item, summary| {
            self.item_text(item, depth + 1, summary)
        });
        if let Err(problem) = read {
            note(summary, problem.to_string());
            texts.push("...".to_owned());
        } else if !whole {
            texts.push("...".to_owned());
        } else if used > SUMMARY_ITEMS {
            note(
                summary,
                format!("a summary shows {SUMMARY_ITEMS} items of each container"),
            );
            texts.push("...".to_owned());
        }

        format!("{open}{}{close}", texts.join(", "))
    }

    fn module_text(
        &self,
        address: VirtualAddress,
        dict: VirtualAddress,
        summary: &mut Summary,
    ) -> String {
        let name = match self.object(dict) {
            Ok(Object::Dict(dict)) => match self.lookup(
                dict,
                &microscope_runtimes::runtime_model::InterpretedKey::Text(b"__name__".to_vec()),
            ) {
                Ok(name) => name.and_then(|name| self.str_text(name)),
                Err(failure) => {
                    note(
                        summary,
                        format!(
                            "a module's name cannot be read: {}",
                            instances::problem(failure)
                        ),
                    );
                    None
                }
            },
            Ok(_) => {
                note(summary, format!("the module at {address:#x} holds no dict"));
                None
            }
            Err(problem) => {
                note(
                    summary,
                    format!("a module's dict cannot be read: {problem}"),
                );
                None
            }
        };

        name.map_or_else(
            || format!("<module object at {address:#x}>"),
            |name| {
                format!(
                    "<module {}>",
                    text::string(&name.chars().map(u32::from).collect::<Vec<_>>())
                )
            },
        )
    }

    fn until_spent<T: Copy>(
        &self,
        items: &[T],
        summary: &mut Summary,
        mut text: impl FnMut(T, &mut Summary) -> String,
    ) -> (Vec<String>, bool) {
        let mut texts = Vec::with_capacity(items.len());
        for &item in items {
            let item = text(item, summary);
            if self.budget.exhaustion().is_some() {
                return (texts, false);
            }

            texts.push(item);
        }

        (texts, true)
    }
}
