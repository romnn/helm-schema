use std::collections::{BTreeMap, BTreeSet};

use helm_schema_ast::{Literal, TemplateExpr};

use super::{eval::local_name, namespace::Namespace};

/// Whether `expression` hands a value to a method, as `"2.0.0" | $version.Scan` does: behind a `|`
/// every stage is called, and one that is no function is a method, which may write.
fn pipes_into_a_method(expression: &TemplateExpr) -> bool {
    matches!(expression, TemplateExpr::Pipeline(stages)
        if stages.iter().skip(1).any(|stage| !matches!(stage, TemplateExpr::Call { .. })))
}

/// Certifies heap effects only; returned values still come from execution.
/// Every writer must target a uniquely bound fresh dictionary. Recursive calls
/// may use the same proof because they cannot write their arguments either.
#[tracing::instrument(skip_all)]
pub(super) fn local_targets(
    source: &str,
    syntax: &crate::analysis_db::ParsedProgramSyntax,
    namespace: &Namespace,
) -> Option<BTreeSet<String>> {
    local_targets_in(
        source,
        syntax,
        helm_schema_syntax::Span::new(0, source.len()),
        Some(namespace),
    )
}

fn checked_expressions(
    syntax: &crate::analysis_db::ParsedProgramSyntax,
    span: helm_schema_syntax::Span,
) -> Option<&[helm_schema_ast::ParsedAction]> {
    use helm_schema_syntax::{ActionKind, ControlKind};

    let start = syntax
        .actions
        .partition_point(|action| action.span.start < span.start);
    let end = syntax
        .actions
        .partition_point(|action| action.span.start < span.end);
    let actions = syntax.actions.get(start..end)?;
    if actions.len() > 128
        || syntax.tree.root_node().has_error()
        || actions.iter().any(|action| {
            matches!(
                action.kind,
                ActionKind::Error
                    | ActionKind::RegionOpen {
                        kind: ControlKind::Block,
                        ..
                    }
            )
        })
    {
        return None;
    }
    Some(syntax.expressions.starting_in(span))
}

pub(super) fn local_targets_in(
    source: &str,
    syntax: &crate::analysis_db::ParsedProgramSyntax,
    span: helm_schema_syntax::Span,
    recursive: Option<&Namespace>,
) -> Option<BTreeSet<String>> {
    let expressions = checked_expressions(syntax, span)?;
    let mut definitions = BTreeMap::new();
    let mut complete = true;
    for action in expressions {
        for expression in action.expressions.iter() {
            expression.walk(|expression| match expression {
                TemplateExpr::VariableDefinition { name, value } => {
                    let name = local_name(name);
                    if name != "_" {
                        let fresh = matches!(value.deparen(), TemplateExpr::Call { function, args } if function == "dict" && args.is_empty());
                        complete &= definitions.insert(name.to_string(), fresh).is_none();
                    }
                }
                TemplateExpr::Assignment { .. } | TemplateExpr::Unknown(_) => complete = false,
                TemplateExpr::Literal(_)
                | TemplateExpr::Field(_)
                | TemplateExpr::Selector { .. }
                | TemplateExpr::Variable(_)
                | TemplateExpr::Call { .. }
                | TemplateExpr::Pipeline(_)
                | TemplateExpr::Parenthesized(_) => {}
            });
        }
    }
    let mut targets = BTreeSet::new();
    for action in expressions {
        for expression in action.expressions.iter() {
            expression.walk(|expression| {
                complete &= !pipes_into_a_method(expression);
                let TemplateExpr::Call { function, args } = expression else {
                    return;
                };
                match function.as_str() {
                    "set" | "unset" => {
                        let Some(TemplateExpr::Variable(name)) = args.first().map(TemplateExpr::deparen) else {
                            complete = false;
                            return;
                        };
                        let name = local_name(name);
                        complete &= definitions.get(name) == Some(&true);
                        targets.insert(name.to_string());
                    }
                    "include" | "template" => {
                        complete &= matches!(args.first().map(TemplateExpr::deparen), Some(TemplateExpr::Literal(Literal::String(name))) if recursive.and_then(|namespace| namespace.program_source(name)) == Some(source));
                    }
                    _ => {
                        complete &= matches!(crate::function_semantics::function_semantics(function).heap_effect, crate::function_semantics::HeapEffect::ReadOnly);
                    }
                }
            });
        }
    }
    let mut nodes = vec![syntax.tree.root_node()];
    while let Some(node) = nodes.pop() {
        if node.end_byte() <= span.start || node.start_byte() >= span.end {
            continue;
        }
        if node.kind() == "range_action" {
            complete &= !helm_schema_ast::range_uses_assignment(node);
            for name in [
                helm_schema_ast::range_destructured_key_variable(node, source),
                helm_schema_ast::range_destructured_value_variable(node, source),
            ]
            .into_iter()
            .flatten()
            {
                complete &= !definitions.contains_key(&name);
            }
        }
        if node.kind() == "range_variable_definition" {
            let mut cursor = node.walk();
            for variable in node
                .children(&mut cursor)
                .take_while(|child| !matches!(child.kind(), ":=" | "="))
                .filter(|child| child.kind() == "variable")
            {
                let name = variable.utf8_text(source.as_bytes()).ok()?;
                complete &= !definitions.contains_key(local_name(name));
            }
        }
        let mut cursor = node.walk();
        nodes.extend(node.named_children(&mut cursor));
    }
    complete.then_some(targets)
}

/// Whether an encoder around `program` can only leave its string constants as they are or break
/// the parse.
pub(super) fn is_safe_to_respell(program: &crate::analysis_db::ParsedProgram) -> bool {
    every_expression(program, |expression| match expression {
        TemplateExpr::Literal(Literal::UnresolvedString(_)) | TemplateExpr::Unknown(_) => false,
        TemplateExpr::Literal(literal) => literal.as_string().is_none_or(is_respelled_alike),
        TemplateExpr::Field(_)
        | TemplateExpr::Selector { .. }
        | TemplateExpr::Variable(_)
        | TemplateExpr::Call { .. }
        | TemplateExpr::Pipeline(_)
        | TemplateExpr::Parenthesized(_)
        | TemplateExpr::VariableDefinition { .. }
        | TemplateExpr::Assignment { .. } => true,
    })
}

/// Whether every encoder writes `text` as itself.
fn is_respelled_alike(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_graphic() && !b"'\"\\<>&".contains(&byte))
}

/// Whether `$` names for the text after `program` what it named before.
pub(super) fn keeps_the_root(program: &crate::analysis_db::ParsedProgram) -> bool {
    every_expression(program, |expression| {
        !matches!(
            expression,
            TemplateExpr::Assignment { name, value: _ }
                | TemplateExpr::VariableDefinition { name, value: _ } if local_name(name) == "$"
        )
    })
}

fn every_expression(
    program: &crate::analysis_db::ParsedProgram,
    holds: impl Fn(&TemplateExpr) -> bool,
) -> bool {
    program.syntax().is_some_and(|syntax| {
        let mut all = true;
        for action in syntax
            .expressions
            .starting_in(helm_schema_syntax::Span::new(0, program.source().len()))
        {
            for expression in action.expressions.iter() {
                expression.walk(|expression| all &= holds(expression));
            }
        }
        all
    })
}

/// Proves that `program` (and every helper it can call in `namespace`) neither defines templates
/// nor performs any heap-mutating operation.
pub(super) fn program_is_read_only(
    program: &crate::analysis_db::ParsedProgram,
    namespace: &Namespace,
) -> bool {
    let mut visited = BTreeSet::from([program.id()]);
    let mut budget = 64_usize;
    program_is_read_only_inner(program, namespace, &mut visited, &mut budget)
}

fn program_is_read_only_inner(
    program: &crate::analysis_db::ParsedProgram,
    namespace: &Namespace,
    visited: &mut BTreeSet<crate::analysis_db::ParsedProgramId>,
    budget: &mut usize,
) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    let Some(syntax) = program.syntax() else {
        return false;
    };
    if syntax.actions.len() > 256
        || syntax.tree.root_node().has_error()
        || !syntax.block_calls.is_empty()
    {
        return false;
    }
    for action in &syntax.actions {
        if matches!(
            action.kind,
            helm_schema_syntax::ActionKind::Error
                | helm_schema_syntax::ActionKind::RegionOpen {
                    kind: helm_schema_syntax::ControlKind::Define
                        | helm_schema_syntax::ControlKind::Block,
                    ..
                }
        ) {
            return false;
        }
    }
    let expressions = syntax
        .expressions
        .starting_in(helm_schema_syntax::Span::new(0, program.source().len()));
    let mut callees = Vec::new();
    let mut read_only = true;
    for action in expressions {
        for expression in action.expressions.iter() {
            expression.walk(|expression| {
                if !read_only {
                    return;
                }
                match expression {
                    TemplateExpr::Call { function, args } => match function.as_str() {
                        "include" | "template" => {
                            let Some(TemplateExpr::Literal(Literal::String(name))) =
                                args.first().map(TemplateExpr::deparen)
                            else {
                                read_only = false;
                                return;
                            };
                            // An encoder can respell any other name into a different one.
                            read_only &= is_respelled_alike(name);
                            callees.push(name.clone());
                        }
                        _ => {
                            read_only &= matches!(
                                crate::function_semantics::function_semantics(function).heap_effect,
                                crate::function_semantics::HeapEffect::ReadOnly
                            );
                        }
                    },
                    TemplateExpr::Unknown(_) => read_only = false,
                    TemplateExpr::Pipeline(_) => read_only &= !pipes_into_a_method(expression),
                    TemplateExpr::Literal(_)
                    | TemplateExpr::Field(_)
                    | TemplateExpr::Selector { .. }
                    | TemplateExpr::Variable(_)
                    | TemplateExpr::Parenthesized(_)
                    | TemplateExpr::VariableDefinition { .. }
                    | TemplateExpr::Assignment { .. } => {}
                }
            });
            if !read_only {
                return false;
            }
        }
    }
    for callee in callees {
        let Some(definitions) = namespace.definitions_for_read_only_check(&callee) else {
            return false;
        };
        for definition in definitions {
            if visited.insert(definition.id())
                && !program_is_read_only_inner(definition, namespace, visited, budget)
            {
                return false;
            }
        }
    }
    true
}
