//! Shape, scan/clause, text-source, type-expression, and template-piece binding.

use std::sync::Arc;

use microscope_core::{BaseTypeEncoding, TypeArgument, TypeInfo, TypeKind, TypeReference};
use microscope_expr::eval::bind::{Mode, bind as bind_expression, bind_condition, bind_value};
use microscope_expr::eval::syntax::Expression;
use microscope_expr::eval::syntax::ast::{BinaryOp, NodeKind};
use microscope_expr::eval::target::{Scope, StepKind, TypeLookup, TypeQuery};
use microscope_expr::eval::types::{
    Category, Ty, TypeSource, category, is_character, representation,
};

use super::super::ViewSet;
use super::super::pattern::{self, Captured, Captures};
use super::super::syntax::{
    self, ArgumentPattern, Clause, Count, DynamicType, Expr, Generator, Item, Pattern, Piece,
    Shape, TypeExpr,
};
use super::{
    BoundCheck, BoundClause, BoundDynamic, BoundField, BoundGenerator, BoundItem, BoundPiece,
    BoundScan, BoundShape, Rejection, TextSource, ViewProgram, ViewScope, bind_format, explain,
    rejection,
};

pub(super) fn bind_part<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
    mode: Mode,
) -> Result<ViewProgram<S::Step>, Rejection> {
    bind_expression(&expr.expression, scope, mode).map_err(|error| rejection(scope, expr, &error))
}

pub(super) fn bind_value_part<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<ViewProgram<S::Step>, Rejection> {
    bind_value(&expr.expression, scope).map_err(|error| rejection(scope, expr, &error))
}

fn bind_condition_part<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<ViewProgram<S::Step>, Rejection> {
    bind_condition(&expr.expression, scope).map_err(|error| rejection(scope, expr, &error))
}

pub(super) fn bind_category<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
    accepts: fn(&Category) -> bool,
    reason: &str,
) -> Result<ViewProgram<S::Step>, Rejection> {
    let program = bind_value_part(expr, scope)?;
    if accepts(&category(scope, program.result())) {
        Ok(program)
    } else {
        Err(Rejection {
            line: expr.line,
            part: expr.text().to_owned(),
            reason: reason.to_owned(),
        })
    }
}

pub(super) fn bind_integer<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<ViewProgram<S::Step>, Rejection> {
    bind_category(
        expr,
        scope,
        |category| matches!(category, Category::Integer { .. }),
        "is not an integer",
    )
}

pub(super) const fn is_pointer(category: &Category) -> bool {
    matches!(category, Category::Pointer(_))
}

const NODES_ARE_POINTERS: &str = "a linked structure's nodes are pointers";

pub(super) fn conjuncts(expr: &Expr) -> Vec<Expr> {
    fn split(
        tree: &microscope_expr::eval::syntax::Tree,
        id: microscope_expr::eval::syntax::ast::NodeId,
        text: &str,
        out: &mut Vec<String>,
    ) {
        match tree.kind(id) {
            NodeKind::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                split(tree, *left, text, out);
                split(tree, *right, text, out);
            }
            _ => out.push(tree.span(id).text(text).trim().to_owned()),
        }
    }

    let Some(tree) = expr.expression.tree() else {
        return vec![expr.clone()];
    };

    let mut texts = Vec::new();

    split(tree, tree.root(), expr.expression.text(), &mut texts);
    let parsed = texts
        .iter()
        .map(|text| Expression::parse_view(text))
        .collect::<Result<Vec<_>, _>>();
    match parsed {
        Ok(expressions) if expressions.len() > 1 => expressions
            .into_iter()
            .map(|expression| Expr {
                expression,
                line: expr.line,
            })
            .collect(),
        _ => vec![expr.clone()],
    }
}

pub(super) fn bind_check<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<BoundCheck<S::Step>, Rejection> {
    let program = bind_condition_part(expr, scope)?;

    let sides = expr.expression.tree().and_then(|tree| {
        let NodeKind::Binary { op, left, right } = tree.kind(tree.root()) else {
            return None;
        };

        if !matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) {
            return None;
        }

        let side = |id| {
            let text = tree.span(id).text(expr.expression.text()).trim().to_owned();
            let expression = Expression::parse_view(&text).ok()?;
            let program = bind_value(&expression, scope).ok()?;
            Some((text, program))
        };

        Some([side(*left)?, side(*right)?])
    });

    Ok(BoundCheck {
        text: expr.text().to_owned(),
        program,
        sides,
    })
}

pub(super) fn bind_shape<S: Scope>(
    shape: &Shape,
    scope: &mut ViewScope<'_, S>,
) -> Result<BoundShape<S::Step>, Rejection> {
    Ok(match shape {
        Shape::Text { pointer, length } => BoundShape::Text {
            source: bind_text_source(pointer, scope)?,
            length: length
                .as_ref()
                .map(|length| bind_integer(length, scope))
                .transpose()?,
        },
        Shape::Value(value) => BoundShape::Value(bind_part(value, scope, Mode::Read)?),
        Shape::Empty(pieces) => BoundShape::Empty(bind_pieces(pieces, scope)?),
        Shape::Sequence {
            count,
            clauses,
            element,
        } => {
            let scan = bind_scan(count, clauses, scope)?;
            let element = bind_part(element, scope, Mode::Read);
            scope.variables.clear();
            BoundShape::Sequence {
                scan,
                element: element?,
            }
        }

        Shape::Map {
            count,
            clauses,
            key,
            value,
        } => {
            let scan = bind_scan(count, clauses, scope)?;
            let bound = bind_part(key, scope, Mode::Read)
                .and_then(|key| Ok((key, bind_part(value, scope, Mode::Read)?)));
            scope.variables.clear();
            let (key, value) = bound?;
            BoundShape::Map { scan, key, value }
        }

        Shape::If {
            condition,
            then,
            otherwise,
        } => BoundShape::If {
            condition: bind_condition_part(condition, scope)?,
            then: Box::new(bind_shape(then, scope)?),
            otherwise: Box::new(bind_shape(otherwise, scope)?),
        },
        Shape::Record { members, tuple } => BoundShape::Record {
            tuple: *tuple
                || (!members.is_empty()
                    && members
                        .iter()
                        .enumerate()
                        .all(|(position, (name, _))| *name == position.to_string())),
            members: members
                .iter()
                .map(|(name, value)| {
                    Ok(BoundField {
                        name: name.as_str().into(),
                        program: bind_part(value, scope, Mode::Read)?,
                    })
                })
                .collect::<Result<_, Rejection>>()?,
        },
        Shape::Dynamic { pointer, ty } => BoundShape::Dynamic {
            pointer: bind_category(pointer, scope, is_pointer, "is not a pointer")?,
            ty: bind_dynamic_type(ty, pointer.line, scope)?,
        },
        Shape::Unmatched(expr) => BoundShape::Unmatched {
            text: expr.text().to_owned(),
            program: bind_value_part(expr, scope)?,
        },
    })
}

fn bind_dynamic_type<S: Scope>(
    ty: &DynamicType,
    line: u32,
    scope: &ViewScope<'_, S>,
) -> Result<BoundDynamic<S::Step>, Rejection> {
    let rejected = |reason: String| Rejection {
        line,
        part: "dynamic".to_owned(),
        reason,
    };

    match ty {
        DynamicType::Fixed(ty) => resolve_type(ty, scope)
            .map(BoundDynamic::Fixed)
            .map_err(rejected),
        DynamicType::Argument { of, index } => {
            let of = resolve_type(of, scope).map_err(rejected)?;
            let info = representation(scope, of)
                .map_err(|reason| rejected(reason.to_string()))?
                .1;
            let types = info
                .identity
                .as_ref()
                .map(|identity| {
                    identity
                        .arguments
                        .iter()
                        .map(|argument| match argument {
                            TypeArgument::Type(reference) => Some(*reference),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(BoundDynamic::Argument {
                types,
                index: bind_integer(index, scope)?,
            })
        }
        DynamicType::Function { ty, code } => {
            let TypeExpr::Named { name, pointers: 0 } = ty else {
                return Err(rejected(
                    "a type a function's arguments complete is named with its arguments".to_owned(),
                ));
            };

            let pattern = syntax::type_pattern(name)
                .map_err(|reason| rejected(format!("`{name}`: {reason}")))?;

            let argument = is_capture_name(name);
            let candidates = if argument {
                Vec::new()
            } else {
                candidates(&pattern, scope)
            };

            if candidates.is_empty() && !argument {
                return Err(rejected(format!("no type is `{name}`")));
            }

            Ok(BoundDynamic::Function {
                code: bind_category(
                    code,
                    scope,
                    |category| matches!(category, Category::Pointer(_) | Category::Integer { .. }),
                    "is not the address of code",
                )?,
                name: name.as_str().into(),
                argument,
                pattern: Arc::new(pattern),
                known: known_types(scope),
                candidates: candidates.into(),
            })
        }
    }
}

fn bind_scan<S: Scope>(
    count: &Count,
    clauses: &[Clause],
    scope: &mut ViewScope<'_, S>,
) -> Result<BoundScan<S::Step>, Rejection> {
    let count = match count {
        Count::Known(count) => Some(bind_integer(count, scope)?),
        Count::Unknown => None,
    };

    let mut bound = Vec::new();

    for clause in clauses {
        match bind_clause(clause, scope) {
            Ok(clause) => bound.push(clause),
            Err(rejection) => {
                scope.variables.clear();
                return Err(rejection);
            }
        }
    }

    Ok(BoundScan {
        count,
        clauses: bound,
    })
}

fn bind_clause<S: Scope>(
    clause: &Clause,
    scope: &mut ViewScope<'_, S>,
) -> Result<BoundClause<S::Step>, Rejection> {
    let before = scope.variables.len();
    let (generator, ty) = match &clause.generator {
        Generator::Range(length) => (
            BoundGenerator::Range(bind_integer(length, scope)?),
            Ty::Exact,
        ),
        Generator::List { head, next } => {
            let (head, ty) = bind_node(head, scope)?;
            let next = bind_link(next, &ty, scope)?;
            (BoundGenerator::List { head, next }, ty)
        }
        Generator::Inorder { root, left, right } => {
            let (root, ty) = bind_node(root, scope)?;
            let left = bind_link(left, &ty, scope)?;
            let right = bind_link(right, &ty, scope)?;
            (BoundGenerator::Inorder { root, left, right }, ty)
        }

        Generator::Kernel {
            name,
            line,
            arguments,
        } => {
            let kernel = scope
                .set
                .kernel(name)
                .or_else(|| ViewSet::built_in().kernel(name))
                .ok_or_else(|| Rejection {
                    line: *line,
                    part: format!("kernel(\"{name}\")"),
                    reason: "no kernel has that name".to_owned(),
                })?;

            let arguments = arguments
                .iter()
                .map(|argument| {
                    bind_category(
                        argument,
                        scope,
                        |category| {
                            matches!(
                                category,
                                Category::Integer { .. } | Category::Pointer(_) | Category::Bool
                            )
                        },
                        "a kernel's arguments are integers, pointers, and truth values",
                    )
                })
                .collect::<Result<_, _>>()?;
            (
                BoundGenerator::Kernel {
                    kernel,
                    arguments,
                    words: clause.variables.len(),
                },
                Ty::Exact,
            )
        }
    };

    for variable in &clause.variables {
        scope.variables.push((variable.clone(), ty.clone(), false));
    }

    let mut items = Vec::new();

    for item in &clause.items {
        items.push(match item {
            Item::Filter(filter) => BoundItem::Filter(bind_condition_part(filter, scope)?),
            Item::Let { name, value } => {
                let program = bind_value_part(value, scope)?;
                let ty = program.result().clone();
                let place = program.is_place() && matches!(ty, Ty::Program(_));
                scope.variables.push((name.clone(), ty, place));
                BoundItem::Let(program)
            }
        });
    }

    let clause = BoundClause { generator, items };

    debug_assert_eq!(
        scope.variables.len() - before,
        clause.width(),
        "a clause puts other than its width of variables in scope"
    );
    Ok(clause)
}

fn bind_node<S: Scope>(
    expr: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<(ViewProgram<S::Step>, Ty), Rejection> {
    let program = bind_category(expr, scope, is_pointer, NODES_ARE_POINTERS)?;
    let ty = program.result().clone();
    Ok((program, ty))
}

fn bind_link<S: Scope>(
    link: &syntax::Link,
    ty: &Ty,
    scope: &mut ViewScope<'_, S>,
) -> Result<ViewProgram<S::Step>, Rejection> {
    scope
        .variables
        .push((link.parameter.clone(), ty.clone(), false));
    let program = bind_category(&link.expression, scope, is_pointer, NODES_ARE_POINTERS);
    scope.variables.pop();
    program
}

fn text_unit_width<S: Scope>(scope: &ViewScope<'_, S>, ty: &Ty) -> Option<usize> {
    match ty {
        Ty::Int(int) => (int.width() == 8).then_some(1),
        Ty::C(_) => is_character(scope, ty).then_some(1),
        Ty::Program(reference) => match representation(scope, *reference) {
            Ok((
                _,
                TypeInfo {
                    kind: TypeKind::Base(base),
                    ..
                },
            )) => match (base.byte_size, base.encoding) {
                (
                    _,
                    BaseTypeEncoding::Boolean
                    | BaseTypeEncoding::Floating
                    | BaseTypeEncoding::ComplexFloating,
                ) => None,
                (1, _) => Some(1),
                (
                    width @ (2 | 4),
                    BaseTypeEncoding::SignedCharacter | BaseTypeEncoding::UnsignedCharacter,
                ) => usize::try_from(width).ok(),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn bind_text_source<S: Scope>(
    pointer: &Expr,
    scope: &ViewScope<'_, S>,
) -> Result<TextSource<S::Step>, Rejection> {
    let program = bind_value_part(pointer, scope)?;
    let refuse = || Rejection {
        line: pointer.line,
        part: pointer.text().to_owned(),
        reason: "`text` takes a pointer to characters, or an array or slice of them".to_owned(),
    };

    match category(scope, program.result()) {
        Category::Pointer(Some(target)) => {
            let width = text_unit_width(scope, &target).ok_or_else(refuse)?;
            Ok(TextSource::Pointer { program, width })
        }
        Category::Array { element, .. } | Category::Slice(element) if program.is_place() => {
            let width = text_unit_width(scope, &Ty::Program(element)).ok_or_else(refuse)?;
            let Ty::Program(from) = program.result() else {
                return Err(refuse());
            };

            let planned = scope
                .plan(*from, StepKind::Index { available: 1 })
                .map_err(|refusal| Rejection {
                    line: pointer.line,
                    part: pointer.text().to_owned(),
                    reason: refusal.message,
                })?;
            if planned.consumed != 1 {
                return Err(refuse());
            }

            Ok(TextSource::Elements {
                program,
                first: planned.step,
                width,
            })
        }
        _ => Err(refuse()),
    }
}

pub(super) fn resolve_type<S: Scope>(
    expr: &TypeExpr,
    scope: &ViewScope<'_, S>,
) -> Result<TypeReference, String> {
    match expr {
        TypeExpr::Named { name, pointers } => {
            if *pointers != 0 {
                return Err(format!(
                    "`{name}*`: a `type` names a type; write the pointer where it is used"
                ));
            }

            match scope.lookup_type(&TypeQuery {
                name: name.clone(),
                tag: None,
            }) {
                TypeLookup::Found(reference) => Ok(reference),
                TypeLookup::Ambiguous(candidates) => Err(format!(
                    "`{name}` names several types: {}",
                    candidates.join(", ")
                )),
                TypeLookup::NotFound if name.contains(['<', '(', '[']) => construct(name, scope),
                TypeLookup::NotFound => Err(format!("no type is named `{name}`")),
            }
        }
        TypeExpr::Nested { of, name } => {
            let of = resolve_type(of, scope)?;
            let outer = scope
                .type_info(of)
                .map(|info| Arc::clone(&info.name))
                .ok_or_else(|| "the type is malformed".to_owned())?;

            for separator in [".", "::"] {
                let full = format!("{outer}{separator}{name}");
                match scope.lookup_type(&TypeQuery {
                    name: full.clone(),
                    tag: None,
                }) {
                    TypeLookup::Found(reference) => return Ok(reference),
                    TypeLookup::Ambiguous(candidates) => {
                        return Err(format!(
                            "`{full}` names several types: {}",
                            candidates.join(", ")
                        ));
                    }
                    TypeLookup::NotFound => {}
                }
            }

            Err(format!("`{outer}` declares no type `{name}`"))
        }
        TypeExpr::TypeOf(expr) => {
            let program = bind_expression(&expr.expression, scope, Mode::Read)
                .map_err(|error| format!("`{}`: {}", expr.text(), explain(scope, expr, &error)))?;
            match program.result() {
                Ty::Program(reference) => Ok(*reference),
                _ => Err(format!("`{}` has no type of the program's", expr.text())),
            }
        }
        TypeExpr::Arg { of, index } => {
            let of = resolve_type(of, scope)?;
            let info = representation(scope, of)
                .map_err(|reason| reason.to_string())?
                .1;
            let argument = info
                .identity
                .as_ref()
                .and_then(|identity| identity.arguments.get(*index as usize).cloned());
            match argument {
                Some(TypeArgument::Type(reference)) => Ok(reference),
                Some(_) => Err(format!("argument {index} of `{}` is not a type", info.name)),
                None => Err(format!("`{}` has no argument {index}", info.name)),
            }
        }
    }
}

fn construct<S: Scope>(name: &str, scope: &ViewScope<'_, S>) -> Result<TypeReference, String> {
    let pattern = syntax::type_pattern(name).map_err(|reason| format!("`{name}`: {reason}"))?;
    let known = known_types(scope);
    if let Some(unknown) = unknown_capture(&pattern, &known) {
        return Err(format!(
            "`{name}`: `{unknown}` is neither an argument the pattern captured nor a type the view names"
        ));
    }

    let mut found = Vec::<TypeReference>::new();

    for candidate in candidates(&pattern, scope) {
        let Some(identity) = scope
            .type_info(candidate)
            .and_then(|info| info.identity.as_deref())
        else {
            continue;
        };

        if pattern::matches_with(&pattern, identity, scope, known.clone()).is_some()
            && !found.iter().any(|other| scope.same_type(*other, candidate))
        {
            found.push(candidate);
        }
    }

    match found.as_slice() {
        [reference] => Ok(*reference),
        [] => Err(format!("no type is `{name}`")),
        _ => Err(format!(
            "`{name}` names several types: {}",
            found
                .iter()
                .filter_map(|reference| scope.type_info(*reference))
                .map(|info| info.name.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn known_types<S: Scope>(scope: &ViewScope<'_, S>) -> Captures {
    let mut known = scope.captures.clone();
    for (type_name, reference) in &scope.types {
        known.retain(|(captured, _)| captured != type_name);
        known.push((type_name.clone(), Captured::Type(*reference)));
    }

    known
}

fn candidates<S: Scope>(pattern: &Pattern, scope: &ViewScope<'_, S>) -> Vec<TypeReference> {
    let language = scope
        .self_type
        .program()
        .and_then(|reference| scope.type_info(reference))
        .and_then(|info| info.identity.as_ref().map(|identity| identity.language));
    scope
        .types_with_base(&pattern.base)
        .into_iter()
        .filter(|candidate| {
            scope
                .type_info(*candidate)
                .and_then(|info| info.identity.as_deref())
                .is_some_and(|identity| {
                    language.is_none_or(|language| identity.language == language)
                })
        })
        .collect()
}

pub(super) fn bind_pieces<S: Scope>(
    pieces: &[Piece],
    scope: &ViewScope<'_, S>,
) -> Result<Vec<BoundPiece<S::Step>>, Rejection> {
    pieces
        .iter()
        .map(|piece| {
            Ok(match piece {
                Piece::Literal(text) => BoundPiece::Literal(text.clone()),
                Piece::Hole { value, format } => BoundPiece::Hole {
                    program: bind_part(value, scope, Mode::Read)?,
                    format: format
                        .as_ref()
                        .map(|format| bind_format(format, value.line, scope))
                        .transpose()?,
                },
            })
        })
        .collect()
}

fn is_capture_name(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
}

fn unknown_capture(pattern: &Pattern, known: &Captures) -> Option<String> {
    pattern
        .arguments
        .iter()
        .flatten()
        .find_map(|argument| match argument {
            ArgumentPattern::Capture(name) if !known.iter().any(|(known, _)| known == name) => {
                Some(name.clone())
            }
            ArgumentPattern::Type(inner) => unknown_capture(inner, known),
            _ => None,
        })
}
