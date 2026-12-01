use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, ast,
    ast::{HasName, HasVisibility, make},
    syntax_editor::{Position, SyntaxEditor},
};

use crate::{
    Result, Selected, Source, expand::Macros, fragment, resolve, source::Location, symbol,
};

#[cfg(feature = "expand")]
mod capture;
mod conditional;
mod imports;

#[cfg(feature = "expand")]
mod invocation;
pub(crate) use imports::{Imports, Reference};

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Options {
    control_flow: bool,
    propagate: bool,
    outputs: Vec<String>,
}

impl Selected<'_> {
    pub fn control_flow(mut self) -> Self {
        self.flow.control_flow = true;
        self
    }

    pub fn propagate(mut self) -> Self {
        self.flow.propagate = true;
        self
    }

    pub fn outputs(mut self, names: impl IntoIterator<Item: Into<String>>) -> Self {
        self.flow.outputs = names.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Clone)]
enum Action {
    Return,
    Break(Option<String>),
    Continue(Option<String>),
}

impl Action {
    fn name(&self) -> String {
        match self {
            Self::Return => "Return".to_owned(),
            Self::Break(label) => {
                format!("Break{}", label.as_deref().map(camel).unwrap_or_default())
            }
            Self::Continue(label) => format!(
                "Continue{}",
                label.as_deref().map(camel).unwrap_or_default()
            ),
        }
    }

    fn expression(&self, value: Option<&str>) -> String {
        let (keyword, label) = match self {
            Self::Return => ("return", None),
            Self::Break(label) => ("break", label.as_deref()),
            Self::Continue(label) => ("continue", label.as_deref()),
        };
        format!(
            "{keyword}{}{}",
            label.map(|label| format!(" {label}")).unwrap_or_default(),
            value.map(|value| format!(" {value}")).unwrap_or_default()
        )
    }
}

struct Jump {
    location: Location,
    target: Location,
    action: Action,
    view: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub token: SyntaxToken,
    pub before: String,
    pub value: String,
    pub after: String,
}

impl Edit {
    fn at(edits: &mut Vec<Self>, token: SyntaxToken) -> &mut Self {
        if let Some(i) = edits.iter().position(|e| e.token == token) {
            return &mut edits[i];
        }
        edits.push(Self {
            value: token.text().to_owned(),
            token,
            before: String::new(),
            after: String::new(),
        });
        edits.last_mut().unwrap()
    }

    pub fn text(&self) -> String {
        format!("{}{}{}", self.before, self.value, self.after)
    }
}

struct Exits {
    macros: Macros,
    jumps: Vec<Jump>,
    tries: Vec<Location>,
    imports: Imports,
    definitions: Vec<Location>,
    track_exits: bool,
}

impl Exits {
    fn collect(
        source: &Source,
        scope: &Location,
        region: &[SyntaxElement],
        retained: &[SyntaxNode],
        mut imports: Imports,
        macros: Macros,
        flow: bool,
    ) -> Result<Self> {
        imports.has_locals |= !retained.is_empty();
        let definitions = if imports.has_locals {
            resolve::declarations(source)
                .into_iter()
                .map(|(_, at)| at)
                .collect()
        } else {
            Vec::new()
        };
        let mut exits = Self {
            macros,
            imports,
            definitions,
            jumps: Vec::new(),
            tries: Vec::new(),
            track_exits: flow,
        };
        for (caller, node) in retained.iter().map(|n| (true, n)).chain(
            region
                .iter()
                .filter_map(SyntaxElement::as_node)
                .map(|n| (false, n)),
        ) {
            let at = scope.at(node.clone());
            let mut ancestors: Vec<_> = at
                .ancestors()
                .into_iter()
                .skip(1)
                .rev()
                .map(|n| (0, n))
                .collect();
            exits.imports.caller = caller.then(|| at.range());
            exits.track_exits = flow && !caller;
            exits.visit(source, &at, 0, node, &mut ancestors, 0)?;
        }
        Ok(exits)
    }

    fn visit(
        &mut self,
        source: &Source,
        site: &Location,
        view: usize,
        node: &SyntaxNode,
        ancestors: &mut Vec<(usize, SyntaxNode)>,
        inside: usize,
    ) -> Result<()> {
        let kind = node.kind();
        if (self.track_exits
            && matches!(
                kind,
                SyntaxKind::RETURN_EXPR
                    | SyntaxKind::TRY_EXPR
                    | SyntaxKind::BREAK_EXPR
                    | SyntaxKind::CONTINUE_EXPR
                    | SyntaxKind::AWAIT_EXPR
            )
            || ast::MacroCall::can_cast(kind)
            || !self.definitions.is_empty()
                && matches!(
                    kind,
                    SyntaxKind::PATH
                        | SyntaxKind::METHOD_CALL_EXPR
                        | SyntaxKind::IDENT_PAT
                        | SyntaxKind::USE_TREE
                ))
            && !site.available(node)
        {
            return Ok(());
        }
        let at = site.at(node.clone());
        if !self.definitions.is_empty() {
            let imports = &mut self.imports;
            imports.caller = imports.caller.map(|_| {
                self.macros
                    .source_range(view, node.text_range())
                    .map(|r| r + site.offset())
                    .unwrap_or_else(|| self.macros.parents(view).last().unwrap_or(site).range())
            });
            let bound = ast::MethodCallExpr::cast(node.clone())
                .and_then(|call| call.name_ref())
                .and_then(|name| {
                    self.macros
                        .bound(source, view, &at, name.syntax().text_range())
                });
            imports.visit(
                &self.definitions,
                &at,
                self.macros.parents(view),
                bound,
                self.macros.source_range(view, node.text_range()),
                self.macros.scope(),
            )?;
        }
        if let Some(call) = ast::MacroCall::cast(node.clone()) {
            if node.parent().is_some_and(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::MACRO_PAT
                        | SyntaxKind::MACRO_TYPE
                        | SyntaxKind::ITEM_LIST
                        | SyntaxKind::ASSOC_ITEM_LIST
                )
            }) {
                return Ok(());
            }
            let (expanded, root) =
                self.macros
                    .expand(source, view, &at, &call, Some(&mut self.imports))?;
            self.visit(source, &at, expanded, &root, ancestors, inside)?;

            if view == 0 && self.track_exits {
                self.macros.record(expanded, at);
            }
            return Ok(());
        }
        let outer = ancestors.len() - inside;

        if self.track_exits
            && kind == SyntaxKind::AWAIT_EXPR
            && view != 0
            && ancestors
                .iter()
                .rev()
                .find(|(_, n)| {
                    ast::Fn::can_cast(n.kind())
                        || ast::ClosureExpr::can_cast(n.kind())
                        || ast::BlockExpr::cast(n.clone())
                            .is_some_and(|b| b.async_token().is_some())
                })
                .is_some_and(|(v, _)| *v == 0)
        {
            self.macros.crossing(view, node);
        }
        if self.track_exits && matches!(kind, SyntaxKind::RETURN_EXPR | SyntaxKind::TRY_EXPR) {
            let (index, (target_view, target)) = ancestors
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (_, n))| {
                    matches!(n.kind(), SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR)
                        || ast::BlockExpr::cast(n.clone()).is_some_and(|b| {
                            b.async_token().is_some()
                                || b.gen_token().is_some()
                                || kind == SyntaxKind::TRY_EXPR && b.try_block_modifier().is_some()
                        })
                })
                .ok_or("exit has no enclosing return context")?;

            if view != 0 && *target_view == 0 && (kind == SyntaxKind::TRY_EXPR || index >= outer) {
                self.macros.crossing(view, node);
            }
            if index < outer {
                let target = site.at(target.clone());
                if kind == SyntaxKind::TRY_EXPR {
                    if !self.tries.iter().any(|t| t.same(&target)) {
                        self.tries.push(target);
                    }
                } else {
                    self.jumps.push(Jump {
                        location: at.clone(),
                        target,
                        action: Action::Return,
                        view,
                    });
                }
            }
        } else if self.track_exits
            && matches!(kind, SyntaxKind::BREAK_EXPR | SyntaxKind::CONTINUE_EXPR)
        {
            let label = node
                .children()
                .find_map(ast::Lifetime::cast)
                .map(|label| label.to_string());
            let (index, (target_view, target)) = ancestors
                .iter()
                .enumerate()
                .rev()
                .take_while(|(_, (_, node))| {
                    !matches!(node.kind(), SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR)
                        && !ast::BlockExpr::cast(node.clone()).is_some_and(|block| {
                            block.async_token().is_some() || block.gen_token().is_some()
                        })
                })
                .find(|(_, (_, node))| {
                    if let Some(label) = &label {
                        node.children()
                            .find_map(ast::Label::cast)
                            .is_some_and(|candidate| {
                                candidate.to_string().trim_end_matches(':') == label
                            })
                    } else {
                        matches!(
                            node.kind(),
                            SyntaxKind::FOR_EXPR | SyntaxKind::WHILE_EXPR | SyntaxKind::LOOP_EXPR
                        )
                    }
                })
                .ok_or("loop exit has no enclosing destination")?;

            if view != 0 && *target_view == 0 {
                self.macros.crossing(view, node);
            }
            if index < outer {
                let action = if kind == SyntaxKind::BREAK_EXPR {
                    Action::Break(label)
                } else {
                    Action::Continue(label)
                };
                self.jumps.push(Jump {
                    location: at.clone(),
                    target: site.at(target.clone()),
                    action,
                    view,
                });
            }
        }
        ancestors.push((view, node.clone()));
        for child in node.children() {
            self.visit(source, site, view, &child, ancestors, inside + 1)?;
        }
        ancestors.pop();
        Ok(())
    }
}

#[derive(Clone)]
struct Exit {
    guard: String,
    action: Action,
    target: Location,
    ty: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum Container {
    Result(String),
    Option,
    ControlFlow(String),
}

impl Container {
    fn of(source: &Source, location: &Location, root: &str) -> Result<Self> {
        let ty = return_type(location)
            .ok_or("propagation requires the enclosing return type declaration")?;
        let (name, arguments) = resolve::type_shape(source, location, &ty)?;
        match (name.as_str(), arguments.as_slice()) {
            ("core::result::Result" | "std::result::Result", [_, error]) => {
                Ok(Self::Result(error.clone()))
            }
            ("core::fmt::Result" | "std::fmt::Result" | "alloc::fmt::Result", []) => {
                Ok(Self::Result(format!("{root}::fmt::Error")))
            }
            ("std::io::Result", [_]) => Ok(Self::Result("::std::io::Error".to_owned())),
            ("std::thread::Result", [_]) => Ok(Self::Result(format!(
                "::std::boxed::Box<dyn {root}::any::Any + {root}::marker::Send + 'static>"
            ))),
            ("core::option::Option" | "std::option::Option", [_]) => Ok(Self::Option),
            (
                "core::ops::ControlFlow"
                | "std::ops::ControlFlow"
                | "core::ops::control_flow::ControlFlow",
                [exit, ..],
            ) => Ok(Self::ControlFlow(exit.clone())),
            _ => Err(format!(
                "cannot propagate through `{ty}`; supply its Result, Option or ControlFlow declaration"
            )
            .into()),
        }
    }

    fn ty(&self, root: &str, output: &str) -> String {
        match self {
            Self::Result(error) => format!("{root}::result::Result<{output}, {error}>"),
            Self::Option => format!("{root}::option::Option<{output}>"),
            Self::ControlFlow(exit) => format!("{root}::ops::ControlFlow<{exit}, {output}>"),
        }
    }

    fn wrap(&self, root: &str, value: &str) -> String {
        let constructor = match self {
            Self::Result(_) => "result::Result::Ok",
            Self::Option => "option::Option::Some",
            Self::ControlFlow(_) => "ops::ControlFlow::Continue",
        };
        format!("{root}::{constructor}({value})")
    }
}

fn std_root(source: &Source, location: &Location) -> &'static str {
    if source.edition >= ra_ap_syntax::Edition::Edition2018 {
        return "::core";
    }
    #[cfg(all(feature = "build", feature = "expand"))]
    let crate_root = location
        .world
        .as_ref()
        .and_then(|w| w.site.as_ref())
        .and_then(|site| {
            let f = site.files.iter().find(|f| f.module.is_empty())?;
            let mut root = Location::root(f.syntax.clone(), site.edition);
            root.world = location.world.clone();
            Some(root)
        })
        .or_else(|| source.roots().find(|r| r.module.is_empty()));
    #[cfg(not(all(feature = "build", feature = "expand")))]
    let crate_root = source.roots().find(|r| r.module.is_empty());
    let Some(crate_root) = crate_root else {
        return "::std";
    };
    let no_std = crate::condition::has_attribute(
        location,
        &crate_root,
        |meta| matches!(meta, ast::Meta::PathMeta(m) if m.path().is_some_and(|p| p.to_string() == "no_std")),
    );
    if no_std {
        return "::core";
    }
    let extern_core = crate_root
        .node
        .children()
        .filter_map(ast::ExternCrate::cast)
        .any(|ext| {
            crate_root.available(ext.syntax())
                && ext.rename().map_or_else(
                    || ext.name_ref().is_some_and(|n| n.text() == "core"),
                    |r| r.name().is_some_and(|n| n.text() == "core"),
                )
        });
    if extern_core { "::core" } else { "::std" }
}

pub(crate) struct Transformed {
    pub body: ast::Expr,
    pub call: ast::Expr,
    pub binding: Option<ast::Pat>,
    pub return_type: Option<ast::Type>,
    pub declaration: Option<ast::Enum>,
    pub retained: Vec<ast::Use>,
}

fn exposes<'a>(
    macros: &mut Macros,
    source: &Source,
    at: &Location,
    nodes: impl Iterator<Item = &'a SyntaxNode>,
) -> Result<bool> {
    for n in nodes {
        let exposes = if let Some(call) = symbol::statement_macro(n.clone()) {
            if !at.available(call.syntax()) {
                continue;
            }
            macros.exposes_declarations(source, 0, &at.at(call.syntax().clone()), &call)?
        } else {
            ast::Item::can_cast(n.kind()) && at.available(n)
        };
        if exposes {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default)]
pub(crate) struct Analysis {
    #[cfg(feature = "expand")]
    macros: Macros,
    jumps: Vec<Jump>,
    exits: Vec<Exit>,
    container: Option<Container>,
    uses: Vec<String>,
    retained: Vec<ast::Use>,
    imports: Vec<(TextRange, String)>,
    bindings: Vec<(String, ast::Pat)>,
    facts: std::collections::BTreeMap<String, bool>,
    world: Option<std::rc::Rc<crate::condition::Case>>,
    root: &'static str,
    #[cfg(feature = "expand")]
    names: HashSet<String>,
    direct: bool,
}

impl Analysis {
    pub fn new(
        source: &Source,
        location: &Location,
        region: &[SyntaxElement],
        signature: &ast::Fn,
        options: &Options,
    ) -> Result<Self> {
        let facts = source
            .world
            .as_deref()
            .map(|c| c.caller_facts())
            .unwrap_or_default();
        let edition = source.edition();
        let tail = crate::region::tail(region);
        let mut scope = location.clone();
        scope.region = Some(region.to_vec());
        let list = region
            .first()
            .and_then(SyntaxElement::parent)
            .and_then(ast::StmtList::cast);
        let direct = tail
            && *options == Options::default()
            && list
                .as_ref()
                .and_then(|l| l.syntax().parent())
                .and_then(|b| b.parent())
                .is_some_and(|f| ast::Fn::can_cast(f.kind()));
        let outside: Vec<_> = list
            .iter()
            .flat_map(|list| list.syntax().children())
            .filter(|n| {
                !scope.contains(&location.at(n.clone())) && !ast::AnyAttr::can_cast(n.kind())
            })
            .collect();
        let mut macros = Macros::default();
        let split = !outside.is_empty()
            && exposes(
                &mut macros,
                source,
                location,
                region.iter().filter_map(SyntaxElement::as_node),
            )?;
        if direct && !split && !exposes(&mut macros, source, location, outside.iter())? {
            return Ok(Self {
                facts,
                world: source.world.clone(),
                direct: true,
                ..Self::default()
            });
        }
        #[cfg(all(feature = "build", feature = "expand"))]
        let discovering = || {
            source.world.as_ref().is_some_and(|w| {
                !w.has_cargo_site() && w.sites.get().is_some_and(|s| !s.is_empty())
            })
        };
        #[cfg(all(feature = "build", feature = "expand"))]
        if discovering() {
            return Ok(Self::default());
        }
        let tail = tail && options.outputs.is_empty();
        let mut bindings: Vec<(String, ast::Pat)> = Vec::new();
        if !options.outputs.is_empty() {
            let end = region
                .last()
                .and_then(SyntaxElement::next_sibling_or_token)
                .ok_or("output bindings have no enclosing continuation")?;
            let mut context = location.at(end.parent().ok_or("output bindings have no scope")?);
            context.region = Some(vec![end]);
            let definitions = resolve::declarations(source)
                .into_iter()
                .map(|(_, location)| location)
                .collect::<Vec<_>>();
            for pattern in &options.outputs {
                let binding = fragment::binding(pattern, edition)?;
                if binding.ref_token().is_some() || binding.pat().is_some() {
                    return Err("an output must be a name or mutable binding".into());
                }
                let name = binding.name().ok_or("output binding has no name")?;
                let declaration = symbol::binding(&definitions, &context, name.text())?;
                if !scope.range().contains_range(declaration.range()) {
                    return Err(
                        format!("output `{name}` is declared outside the selected region").into(),
                    );
                }
                bindings.push((name.text().to_owned(), binding.into()));
            }
        }
        let imports = Imports::new(source, &scope, signature, &mut macros)?;
        #[cfg(all(feature = "build", feature = "expand"))]
        if discovering() {
            return Ok(Self::default());
        }
        let Exits {
            macros,
            jumps,
            tries,
            mut imports,
            definitions,
            ..
        } = Exits::collect(
            source,
            location,
            region,
            if split { &outside } else { &[] },
            imports,
            macros,
            !direct,
        )?;
        let root = std_root(source, location);
        let container = if !tries.is_empty() && options.propagate {
            let [target] = tries.as_slice() else {
                return Err("selected region has several external return contexts".into());
            };
            Some(Container::of(source, target, root)?)
        } else {
            None
        };
        if !tries.is_empty()
            && !options.propagate
            && (!tail || options.control_flow && !jumps.is_empty())
        {
            return Err("? leaves the selected region; enable propagate".into());
        }
        if !options.control_flow
            && let Some(jump) = jumps
                .iter()
                .find(|jump| !matches!(jump.action, Action::Return) || !tail || container.is_some())
        {
            let site = macros.parents(jump.view).last().unwrap_or(&jump.location);
            return Err(format!(
                "`{}` at {:?} can {} outside the selected region; enable control_flow",
                site.node,
                site.range(),
                jump.action.expression(None)
            )
            .into());
        }
        let mut exits = Vec::<Exit>::new();
        if options.control_flow {
            for jump in &jumps {
                if !exits.iter().any(|e| e.matches(&jump.action, &jump.target)) {
                    let ty = match &jump.action {
                        Action::Return => {
                            let expression = ast::ReturnExpr::cast(jump.location.node.clone())
                                .and_then(|expression| expression.expr());
                            Some(
                                if let Some(ty) = return_type(&jump.target)
                                    .and_then(|ty| {
                                        resolve::retarget_type(
                                            source,
                                            &jump.target,
                                            &imports.destination,
                                            ty,
                                        )
                                    })
                                    .or_else(|| {
                                        expression.as_ref().and_then(|expression| {
                                            resolve::value_type(
                                                source,
                                                &jump.location,
                                                &imports.destination,
                                                expression,
                                            )
                                        })
                                    })
                                {
                                    ty.to_string()
                                } else if expression.is_none() {
                                    "()".to_owned()
                                } else {
                                    return Err("return value needs a declared type in its enclosing signature or expression".into());
                                },
                            )
                        }
                        Action::Break(_) => {
                            let breaks = jumps
                                .iter()
                                .filter(|candidate| {
                                    matches!(candidate.action, Action::Break(_))
                                        && candidate.target.same(&jump.target)
                                })
                                .map(|candidate| {
                                    (
                                        candidate,
                                        ast::BreakExpr::cast(candidate.location.node.clone())
                                            .and_then(|expression| expression.expr()),
                                    )
                                })
                                .collect::<Vec<_>>();
                            breaks
                                .iter()
                                .find_map(|(candidate, expression)| {
                                    expression.as_ref().map(|expression| (*candidate, expression))
                                })
                                .map(|(candidate, expression)| {
                                    if breaks.iter().any(|(_, expression)| expression.is_none()) {
                                        return Ok("()".to_owned());
                                    }
                                    resolve::expected_type(&candidate.target)
                                        .and_then(|ty| {
                                            resolve::retarget_type(
                                                source,
                                                &candidate.target,
                                                &imports.destination,
                                                ty,
                                            )
                                        })
                                        .or_else(|| {
                                            resolve::value_type(
                                                source,
                                                &candidate.location,
                                                &imports.destination,
                                                expression,
                                            )
                                        })
                                        .map(|ty| ty.to_string())
                                        .ok_or(
                                            "break value needs a declared type in its destination or expression",
                                        )
                                })
                                .transpose()?
                        }
                        Action::Continue(_) => None,
                    };
                    exits.push(Exit {
                        action: jump.action.clone(),
                        target: jump.target.clone(),
                        ty,
                        guard: String::new(),
                    });
                }
            }
        }
        let mut changes = Vec::new();
        let retained = imports.partition(region, &mut changes, &definitions)?;
        #[cfg(feature = "expand")]
        let (macros, names) = {
            let mut macros = macros;
            let mut names = HashSet::new();
            if (options.control_flow || (!bindings.is_empty() && has_tail_value(region)))
                && let Some(first) = region.first()
            {
                macros.binding_names(source, location, first.text_range(), &mut names)?;
            }
            macros.finish();
            (macros, names)
        };
        Ok(Self {
            facts,
            world: source.world.clone(),
            root,
            #[cfg(feature = "expand")]
            macros,
            jumps,
            exits,
            container,
            uses: imports.uses,
            retained,
            imports: changes,
            bindings,
            #[cfg(feature = "expand")]
            names,
            direct: false,
        })
    }

    fn encode(&self, contract: &Contract) -> Result<Vec<Vec<Edit>>> {
        let mut views = vec![Vec::new()];
        for jump in &self.jumps {
            let Some(exit) = contract
                .exits
                .iter()
                .find(|e| e.matches(&jump.action, &jump.target))
            else {
                continue;
            };
            if views.len() <= jump.view {
                views.resize_with(jump.view + 1, Vec::new);
            }
            let edits = &mut views[jump.view];
            let node = &jump.location.node;
            let keyword = node
                .children_with_tokens()
                .filter_map(|e| e.into_token())
                .find(|t| {
                    matches!(
                        t.kind(),
                        ra_ap_syntax::T![return]
                            | ra_ap_syntax::T![break]
                            | ra_ap_syntax::T![continue]
                    )
                })
                .ok_or("control-flow expression has no keyword")?;
            let operand = node.children().find_map(ast::Expr::cast);
            let wrapped = contract.wrap_exit(exit, "#");
            if let Some(label) = node.children().find_map(ast::Lifetime::cast) {
                for token in label
                    .syntax()
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                {
                    Edit::at(edits, token).value.clear();
                }
            }
            if let Some(operand) = operand {
                if keyword.kind() != ra_ap_syntax::T![return] {
                    Edit::at(edits, keyword).value = "return".to_owned();
                }
                let (open, close) = wrapped
                    .split_once('#')
                    .ok_or("exit variant has no value slot")?;
                let first = operand
                    .syntax()
                    .first_token()
                    .ok_or("exit value has no tokens")?;
                let last = operand
                    .syntax()
                    .last_token()
                    .ok_or("exit value has no tokens")?;
                Edit::at(edits, first).before.push_str(open);
                Edit::at(edits, last).after.insert_str(0, close);
            } else {
                Edit::at(edits, keyword).value = format!("return {}", wrapped.replace('#', "()"));
            }
        }
        Ok(views)
    }

    pub fn render(
        &self,
        edition: ra_ap_syntax::Edition,
        region: &[SyntaxElement],
        signature: &ast::Fn,
        call: ast::Expr,
        contract: &Contract,
        writes: &[(TextRange, String)],
    ) -> Result<Transformed> {
        let exits = &contract.exits;
        let container = &contract.container;
        let bindings = &self.bindings;
        if self.direct && contract.uses.is_empty() && writes.is_empty() {
            return Ok(Transformed {
                body: fragment::block(region, edition)?,
                call,
                binding: None,
                return_type: None,
                declaration: None,
                retained: Vec::new(),
            });
        }
        let name = &contract.name;
        let declaration = if exits.len() > 1 {
            let parameters = exits
                .iter()
                .filter(|exit| exit.ty.is_some())
                .map(|exit| format!("{}{}Value", exit.guard, exit.action.name()))
                .collect::<Vec<_>>();
            let generics = if parameters.is_empty() {
                String::new()
            } else {
                format!("<{}>", parameters.join(", "))
            };
            let variants = exits
                .iter()
                .map(|exit| {
                    let variant = exit.action.name();
                    if exit.ty.is_some() {
                        format!("{}{variant}({variant}Value)", exit.guard)
                    } else {
                        format!("{}{variant}", exit.guard)
                    }
                })
                .collect::<Vec<_>>()
                .join(",\n    ");
            let visibility = signature
                .visibility()
                .map(|visibility| format!("{visibility} "))
                .unwrap_or_default();
            Some(fragment::one::<ast::Enum>(&fragment::file(
                &format!("{visibility}enum {name}{generics} {{\n    {variants},\n}}"),
                edition,
            )?)?)
        } else {
            None
        };
        let prefix = if region.first().is_some_and(|element| {
            element.kind() == SyntaxKind::WHITESPACE && element.to_string().contains('\n')
        }) {
            String::new()
        } else {
            let indentation = region
                .iter()
                .find_map(SyntaxElement::as_node)
                .map(fragment::indentation)
                .unwrap_or_default();
            format!("\n{indentation}")
        };
        let mut contents = region.iter().map(ToString::to_string).collect::<String>();
        let mut edits = self.imports.clone();
        edits.extend_from_slice(writes);
        let start = region
            .first()
            .ok_or("empty extraction region")?
            .text_range()
            .start();
        edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start()));
        for (r, text) in edits {
            contents.replace_range(std::ops::Range::<usize>::from(r - start), &text);
        }
        let uses = contract.uses.join("\n");
        let body = fragment::expression(&format!("{{{uses}{prefix}{contents}}}"), edition)?;
        let elements = body
            .syntax()
            .children()
            .find_map(ast::StmtList::cast)
            .ok_or("extracted body has no statements")?
            .syntax()
            .children_with_tokens()
            .skip(1)
            .take_while(|element| element.kind() != ra_ap_syntax::T!['}'])
            .collect::<Vec<_>>();
        let mut body = fragment::block(&elements, edition)?;
        let mut output = signature
            .ret_type()
            .and_then(|ret| ret.ty())
            .map(|ty| ty.to_string())
            .unwrap_or_else(|| "()".to_owned());
        let block =
            ast::BlockExpr::cast(body.syntax().clone()).ok_or("extracted body is not a block")?;
        let list = block
            .stmt_list()
            .ok_or("extracted body has no statements")?;
        let mut value = list
            .tail_expr()
            .map(|expression| fragment::indent(expression.syntax(), "").to_string())
            .unwrap_or_else(|| "()".to_owned());
        let result = has_tail_value(region);
        if !bindings.is_empty() {
            let mut values = Vec::new();
            if result {
                values.push(fragment::expression(&value, edition)?);
            }
            values.extend(
                bindings
                    .iter()
                    .map(|(name, _)| fragment::expression(name, edition))
                    .collect::<Result<Vec<_>>>()?,
            );
            value = match values.as_slice() {
                [value] => value.to_string(),
                _ => make::expr_tuple(values).to_string(),
            };
        }
        let root = contract.root();
        let mut call = call.to_string();
        if !exits.is_empty() {
            let ty = &contract.ty;
            output = format!("{root}::ops::ControlFlow<{ty}, {output}>");
            value = format!("{root}::ops::ControlFlow::Continue({value})");
        }
        if let Some(container) = container {
            output = container.ty(root, &output);
            value = container.wrap(root, &value);
            call.push('?');
        }
        let mut fresh = contract.names.bindings();
        let val = fresh("value");
        if !exits.is_empty() {
            let mut arms = vec![format!(
                "{root}::ops::ControlFlow::Continue({val}) => {val}"
            )];
            for exit in exits {
                let binding = exit.ty.as_ref().map(|_| val.as_str());
                let pattern = if declaration.is_some() {
                    let variant = format!("{name}::{}", exit.action.name());
                    if binding.is_some() {
                        format!("{variant}({val})")
                    } else {
                        variant
                    }
                } else if binding.is_some() {
                    val.clone()
                } else {
                    "()".to_owned()
                };
                arms.push(format!(
                    "{}{root}::ops::ControlFlow::Break({pattern}) => {}",
                    exit.guard,
                    exit.action.expression(binding)
                ));
            }
            call = format!("match {call} {{\n    {},\n}}", arms.join(",\n    "));
        }
        let transformed = !exits.is_empty() || container.is_some();
        if (transformed || !bindings.is_empty()) && !diverges(block.syntax()) {
            let (editor, _) = SyntaxEditor::new(body.syntax().clone());
            let value = fragment::expression(&value, edition)?;
            let value = fragment::indent(value.syntax(), "    ");
            if let Some(tail) = list.tail_expr()
                && (bindings.is_empty() || result)
            {
                editor.replace(tail.syntax(), value);
            } else {
                if let Some(tail) = list.tail_expr() {
                    editor.replace(tail.syntax(), make::expr_stmt(tail.clone()).syntax());
                }
                let close = list
                    .r_curly_token()
                    .ok_or("extracted body has no closing brace")?;
                if let Some(space) = close
                    .prev_sibling_or_token()
                    .filter(|element| element.kind() == SyntaxKind::WHITESPACE)
                {
                    editor.delete(space);
                }
                editor.insert_all(
                    Position::before(close),
                    vec![
                        make::tokens::whitespace("\n    ").into(),
                        value.into(),
                        make::tokens::whitespace("\n").into(),
                    ],
                );
            }
            body = ast::Expr::cast(editor.finish().new_root().clone())
                .ok_or("extracted body is not an expression")?;
        }
        let binding = if bindings.is_empty() {
            None
        } else if result {
            let patterns = bindings
                .iter()
                .map(|(name, _)| fresh(&format!("_{}", name.trim_start_matches("r#"))))
                .collect::<Vec<_>>()
                .join(", ");
            call = format!("match {call} {{ ({val}, {patterns}) => {val} }}");
            None
        } else {
            Some(match bindings.as_slice() {
                [(_, binding)] => binding.clone(),
                _ => make::tuple_pat(bindings.iter().map(|(_, binding)| binding.clone())).into(),
            })
        };
        Ok(Transformed {
            retained: self.retained.clone(),
            body,
            call: fragment::expression(&call, edition)?,
            binding,
            return_type: transformed
                .then(|| fragment::ty(&output, edition))
                .transpose()?,
            declaration,
        })
    }
}

pub(super) fn has_tail_value(region: &[SyntaxElement]) -> bool {
    region
        .iter()
        .rfind(|element| !element.kind().is_trivia())
        .and_then(SyntaxElement::as_node)
        .is_some_and(|node| ast::Expr::can_cast(node.kind()) && !diverges(node))
}

fn diverges(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::RETURN_EXPR | SyntaxKind::BREAK_EXPR | SyntaxKind::CONTINUE_EXPR => true,
        SyntaxKind::STMT_LIST | SyntaxKind::EXPR_STMT => {
            node.children().last().is_some_and(|node| diverges(&node))
        }
        SyntaxKind::BLOCK_EXPR => ast::BlockExpr::cast(node.clone()).is_some_and(|block| {
            block.modifier().is_none()
                && block
                    .stmt_list()
                    .is_some_and(|list| diverges(list.syntax()))
        }),
        SyntaxKind::IF_EXPR => ast::IfExpr::cast(node.clone()).is_some_and(|expression| {
            expression
                .then_branch()
                .is_some_and(|branch| diverges(branch.syntax()))
                && expression.else_branch().is_some_and(|branch| match branch {
                    ast::ElseBranch::Block(block) => diverges(block.syntax()),
                    ast::ElseBranch::IfExpr(expression) => diverges(expression.syntax()),
                })
        }),
        SyntaxKind::MATCH_EXPR => ast::MatchExpr::cast(node.clone())
            .and_then(|expression| expression.match_arm_list())
            .is_some_and(|list| {
                list.arms().next().is_some()
                    && list.arms().all(|arm| {
                        arm.expr()
                            .is_some_and(|expression| diverges(expression.syntax()))
                    })
            }),
        _ => false,
    }
}

fn return_type(location: &Location) -> Option<ast::Type> {
    if let Some(function) = ast::Fn::cast(location.node.clone()) {
        function
            .ret_type()
            .and_then(|ret| ret.ty())
            .or_else(|| fragment::ty("()", location.edition).ok())
    } else if let Some(closure) = ast::ClosureExpr::cast(location.node.clone()) {
        closure.ret_type().and_then(|ret| ret.ty())
    } else {
        resolve::expected_type(location)
    }
}

fn camel(name: &str) -> String {
    name.trim_start_matches('\'')
        .trim_start_matches("r#")
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            characters
                .next()
                .map(|first| first.to_uppercase().chain(characters).collect::<String>())
                .unwrap_or_default()
        })
        .collect()
}

impl Exit {
    fn matches(&self, action: &Action, target: &Location) -> bool {
        std::mem::discriminant(&self.action) == std::mem::discriminant(action)
            && self.target.same(target)
    }
}

#[derive(Default)]
pub(crate) struct Contract {
    root: &'static str,
    name: String,
    ty: String,
    exits: Vec<Exit>,
    container: Option<Container>,
    uses: Vec<String>,
    names: Names,
}

impl Contract {
    fn root(&self) -> &'static str {
        if self.root.is_empty() {
            "::core"
        } else {
            self.root
        }
    }

    fn wrap_exit(&self, exit: &Exit, operand: &str) -> String {
        let value = if self.exits.len() == 1 {
            operand.into()
        } else {
            let variant = format!("{}::{}", self.name, exit.action.name());
            if exit.ty.is_some() {
                format!("{variant}({operand})")
            } else {
                variant
            }
        };
        let root = self.root();
        let jump = format!("{root}::ops::ControlFlow::Break({value})");
        self.container
            .as_ref()
            .map_or_else(|| jump.clone(), |c| c.wrap(root, &jump))
    }
}

#[derive(Default)]
struct Names(HashSet<String>);

impl Names {
    fn collect(&mut self, node: &SyntaxNode) {
        self.0.extend(
            node.descendants_with_tokens()
                .filter_map(|e| e.into_token())
                .filter(|t| t.kind() == SyntaxKind::IDENT)
                .map(|t| resolve::ident(t.text()).to_owned()),
        );
    }

    fn sources(&mut self, source: &Source) {
        let mut pending = vec![source];
        let mut seen = HashSet::new();
        while let Some(source) = pending.pop() {
            if seen.insert(std::ptr::from_ref(source)) {
                for root in source.roots() {
                    self.collect(&root.node);
                }
                #[cfg(feature = "expand")]
                pending.extend(source.dependencies.iter().map(|(_, dep)| dep.as_ref()));
            }
        }
    }

    fn bindings(&self) -> impl FnMut(&str) -> String {
        let mut bound = HashSet::new();
        move |base| {
            let mut name = base.to_owned();
            while self.0.contains(&name) || !bound.insert(name.clone()) {
                name.insert(0, '_');
            }
            name
        }
    }
}
