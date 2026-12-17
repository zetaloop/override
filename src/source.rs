use std::{cell::RefCell, collections::HashMap, fmt, rc::Rc};

use ra_ap_syntax::{
    AstNode, Edition, SyntaxElement, SyntaxNode, SyntaxToken, TextRange, TextSize, ast,
    syntax_editor::{SyntaxAnnotation, SyntaxEditor},
};

use crate::{Boundary, Result, Selector, flow, fragment, resolve::method::Target, symbol};

type MacroInputs = HashMap<(Edition, ast::TokenTree), Option<(SyntaxNode, bool)>>;

#[derive(Clone)]
pub struct Source {
    pub(crate) dependencies: Vec<(String, Rc<Source>)>,
    #[cfg(feature = "build")]
    pub(crate) input: Option<crate::sources::Input>,
    pub(crate) world: Option<Rc<crate::condition::Case>>,
    pub(crate) root: SyntaxNode,
    pub(crate) edition: Edition,
    pub(crate) module: String,
    modules: Vec<(Option<String>, SyntaxNode, Edition)>,
    methods: Vec<(SyntaxToken, Target)>,
    inputs: Rc<RefCell<MacroInputs>>,
}

impl Source {
    pub fn parse(text: &str, edition: Edition) -> Result<Self> {
        Ok(Self {
            dependencies: Vec::new(),
            #[cfg(feature = "build")]
            input: None,
            world: None,
            root: fragment::file(text, edition)?,
            edition,
            module: String::new(),
            modules: Vec::new(),
            methods: Vec::new(),
            inputs: Default::default(),
        })
    }

    pub fn edition(&self) -> Edition {
        self.edition
    }

    pub(crate) fn in_case(
        &self,
        location: &Location,
        case: &Rc<crate::condition::Case>,
    ) -> (Self, Location) {
        let mut source = self.clone();
        let mut location = location.clone();
        source.world = Some(case.clone());
        location.world = Some(case.clone());
        #[cfg(feature = "build")]
        if let Some(site) = &case.site {
            source.module.clone_from(&site.module);
            location.module.clone_from(&site.module);
            location.edition = site.edition;
            source.edition = site.edition;
        }
        case.source.get_or_init(|| {
            let mut src = self.clone();
            src.world = None;
            src
        });
        (source, location)
    }

    pub fn set_module(&mut self, module: &str) -> Result<()> {
        self.module = if module.is_empty() {
            String::new()
        } else {
            crate::resolve::symbol(module, self.edition)?
        };
        Ok(())
    }

    pub fn add_source(&mut self, module: &str, source: &Source) {
        self.modules
            .push((Some(module.to_owned()), source.root.clone(), source.edition));
    }

    pub fn add_dependency(&mut self, alias: &str, source: impl crate::Dependency) -> Result<()> {
        let name = fragment::name(alias, self.edition)?;
        self.dependencies
            .push((name.to_string(), source.into_source(self.edition)?));
        Ok(())
    }

    pub fn bind_method(&mut self, selector: Selector, target: &str) -> Result<()> {
        let at = self.locate(&selector)?;
        let name = ast::MethodCallExpr::cast(at.node.clone())
            .and_then(|call| call.name_ref())
            .ok_or("a method binding needs a selected method call")?;
        let target = Target::parse(target, name.text(), self.edition)?;
        let token = token_at(&self.root, at.at(name.syntax().clone()).range())
            .ok_or("method name has no source token")?;
        if let Some((_, binding)) = self.methods.iter_mut().find(|(t, _)| *t == token) {
            *binding = target;
        } else {
            self.methods.push((token, target));
        }
        Ok(())
    }

    pub(crate) fn bound(&self, at: &Location, name: TextRange) -> Option<&Target> {
        if at.file_root() != &self.root {
            return None;
        }
        let range = name + at.offset();
        self.methods
            .iter()
            .find_map(|(token, target)| (token.text_range() == range).then_some(target))
    }

    pub(crate) fn call_model(
        &self,
        at: &Location,
        replacement: Option<&str>,
    ) -> Result<Option<Location>> {
        self.model(at, replacement, |g, loc| g.callable(loc))
    }

    pub(crate) fn model(
        &self,
        at: &Location,
        replacement: Option<&str>,
        query: impl FnOnce(&crate::expand::CallGraph, &Location) -> Option<Location>,
    ) -> Result<Option<Location>> {
        let mut text = self.to_string().into_bytes();
        let mut offset = TextSize::default();
        for frame in &at.parents {
            let tree = frame.tree.syntax().text_range();
            let call = frame
                .tree
                .syntax()
                .parent()
                .and_then(ast::MacroCall::cast)
                .ok_or("macro input has no enclosing call")?;
            let header = TextRange::new(call.syntax().text_range().start(), tree.start()) + offset;
            // Macro input may spell a Rust call even when its expansion is only text.
            for b in &mut text[std::ops::Range::<usize>::from(header)] {
                if !matches!(*b, b'\n' | b'\r') {
                    *b = b' ';
                }
            }
            offset += tree.start() + TextSize::from(u32::from(!frame.delimited));
        }
        let mut text = String::from_utf8(text)?;
        let range = at.range();
        let end = if let Some(expr) = replacement {
            text.replace_range(std::ops::Range::<usize>::from(range), expr);
            range.start() + TextSize::of(expr)
        } else {
            range.end()
        };
        let mut model = self.clone();
        model.root = ra_ap_syntax::SourceFile::parse(&text, at.edition).syntax_node();
        let actual = TextRange::new(range.start(), end);
        let Some(call) = model.root.covering_element(actual).ancestors().find(|n| {
            n.text_range() == actual
                && (n.kind() == at.node.kind()
                    || replacement.is_some() && ast::CallExpr::can_cast(n.kind()))
        }) else {
            return Ok(None);
        };
        let site = at.at(call);
        let Some(d) =
            crate::expand::CallGraph::for_source(&model, &site)?.and_then(|g| query(&g, &site))
        else {
            return Ok(None);
        };
        if d.file_root() != &model.root {
            return Ok(Some(d));
        }
        let r = d.range();
        let r = if r.start() >= end {
            r - end + range.end()
        } else {
            r
        };
        let n = self
            .root
            .covering_element(r)
            .ancestors()
            .find(|n| n.kind() == d.node.kind() && n.text_range() == r);
        Ok(n.map(|n| at.at(n)))
    }

    fn finish(
        &self,
        editor: SyntaxEditor,
        original: &SyntaxNode,
        offset: TextSize,
        inserted: impl IntoIterator<Item = (SyntaxToken, Target)>,
    ) -> (SyntaxNode, Vec<(SyntaxToken, Target)>) {
        let existing = self.methods.iter().filter_map(|(token, target)| {
            let range = token.text_range().checked_sub(offset)?;
            Some((token_at(original, range)?, target.clone()))
        });
        let annotations = existing
            .chain(inserted)
            .map(|(token, target)| {
                let mark = SyntaxAnnotation::default();
                editor.add_annotation(token, mark);
                (mark, target)
            })
            .collect::<Vec<_>>();
        let edit = editor.finish();
        let methods = annotations
            .into_iter()
            .flat_map(|(mark, target)| {
                edit.find_annotation(mark)
                    .iter()
                    .filter_map(SyntaxElement::as_token)
                    .cloned()
                    .map(move |token| (token, target.clone()))
            })
            .collect();
        (edit.new_root().clone(), methods)
    }

    pub(crate) fn roots(&self) -> impl Iterator<Item = Location> + '_ {
        std::iter::once((&self.module, &self.root, self.edition))
            .chain(
                self.modules
                    .iter()
                    .map(|(m, r, e)| (m.as_ref().unwrap_or(&self.module), r, *e)),
            )
            .map(|(module, node, edition)| {
                let mut root = Location::root(node.clone(), edition);
                root.module = module.clone();
                root.world = self.world.clone();
                root
            })
    }

    pub(crate) fn reparse(&mut self) -> Result<()> {
        self.root = fragment::file(&self.to_string(), self.edition)?;
        self.methods.retain_mut(|(token, _)| {
            let Some(new) =
                token_at(&self.root, token.text_range()).filter(|t| t.text() == token.text())
            else {
                return false;
            };
            *token = new;
            true
        });
        Ok(())
    }

    pub fn describe(&mut self, description: &str) -> Result<()> {
        let root = match fragment::file(description, self.edition) {
            Ok(root) => root,
            Err(declaration_error) => {
                let text = format!("fn f() {{ let {description} = (); }}");
                let root = fragment::file(&text, self.edition).map_err(|pattern_error| {
                    format!("invalid interface declaration ({declaration_error}) or binding pattern ({pattern_error})")
                })?;
                let binding = fragment::one::<ast::LetStmt>(&root)?;
                let pattern = binding.pat().ok_or("description has no binding pattern")?;
                if !matches!(
                    pattern,
                    ast::Pat::TupleStructPat(_) | ast::Pat::RecordPat(_)
                ) {
                    return Err("a binding description must name its type or variant".into());
                }
                pattern.syntax().clone_subtree()
            }
        };
        self.modules.push((None, root, self.edition));
        Ok(())
    }

    pub fn select(&mut self, selector: Selector) -> Result<Selected<'_>> {
        let location = self.locate(&selector)?;
        Ok(Selected {
            source: self,
            location,
            flow: flow::Options::default(),
            position: None,
        })
    }

    pub fn declaration(&self, selector: Selector) -> Result<Declaration> {
        Ok(self.locate(&selector)?.into_declaration())
    }

    pub(crate) fn find_at(
        &self,
        start: TextSize,
        matches: impl Fn(&SyntaxNode) -> bool,
    ) -> Option<Location> {
        self.roots().next()?.find_at(self, start, &matches)
    }

    fn locate(&self, selector: &Selector) -> Result<Location> {
        let matches = selector.resolve(self, &[self.roots().next().unwrap()])?;
        match matches.as_slice() {
            [location] => {
                let mut location = location.clone();
                if location.symbol.is_some() && location.conditions.is_empty() {
                    location.declaration = Some(Box::new(symbol::declaration(self, &location)?));
                }
                Ok(location)
            }
            [] => Err(format!("no target matches {selector:?}").into()),
            _ => Err(format!(
                "ambiguous target {selector:?}: {}",
                matches
                    .iter()
                    .map(|location| format!(
                        "{} at {:?}",
                        crate::resolve::qualified(location),
                        location.range()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into()),
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.root, formatter)
    }
}

fn token_at(root: &SyntaxNode, range: TextRange) -> Option<SyntaxToken> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    root.token_at_offset(range.start())
        .right_biased()
        .filter(|t| t.text_range() == range)
}

#[derive(Clone, Debug)]
pub struct Declaration {
    pub(crate) location: Location,
}

impl Declaration {
    pub fn parse(signature: &str, edition: Edition) -> Result<Self> {
        let function = fragment::signature(signature, edition)?;
        let root = function
            .syntax()
            .ancestors()
            .last()
            .ok_or("missing declaration root")?;
        Ok(Self {
            location: Location::root(root, edition).at(function.syntax().clone()),
        })
    }
}

pub struct Selected<'a> {
    pub(crate) source: &'a mut Source,
    pub(crate) location: Location,
    pub(crate) flow: flow::Options,
    pub(crate) position: Option<Boundary>,
}

impl Selected<'_> {
    pub fn text(&self) -> String {
        self.location.region.as_ref().map_or_else(
            || self.location.node.to_string(),
            |region| region.iter().map(ToString::to_string).collect(),
        )
    }

    pub fn declaration(&self) -> Declaration {
        self.location.clone().into_declaration()
    }

    pub(crate) fn edit<T>(
        self,
        operation: impl FnOnce(&SyntaxEditor, &SyntaxNode, Edition) -> Result<T>,
    ) -> Result<T> {
        if self.location.symbol.is_some() {
            return Err("a symbol selection supports redirection".into());
        }
        if self.flow != flow::Options::default() {
            return Err("extraction options require extract()".into());
        }
        if self.position.is_some() {
            return Err("an insertion position requires adding a member".into());
        }
        let (editor, _) = SyntaxEditor::new(self.location.root.clone());
        let node = self
            .location
            .object()
            .ok_or("this edit requires a single syntax node")?;
        let result = operation(&editor, node, self.source.edition)?;
        let mut offset = self.location.offset();
        let (mut root, mut methods) = self.source.finish(editor, &self.location.root, offset, []);
        for parent in self.location.parents.iter().rev() {
            let text = root.to_string();
            let body = if parent.delimited {
                text.get(1..text.len().saturating_sub(1))
                    .ok_or("macro fragment has no delimiters")?
            } else {
                &text
            };
            let tree = fragment::token_tree(body, &parent.tree, self.source.edition)?;
            let delimiter = TextSize::from(u32::from(!parent.delimited));
            let start = tree.syntax().text_range().start() + delimiter;
            let inserted = methods.into_iter().filter_map(|(token, target)| {
                Some((token_at(tree.syntax(), token.text_range() + start)?, target))
            });
            offset -= parent.tree.syntax().text_range().start() + delimiter;
            let (editor, _) = SyntaxEditor::new(parent.root.clone());
            editor.replace(parent.tree.syntax(), tree.syntax());
            (root, methods) = self.source.finish(editor, &parent.root, offset, inserted);
        }
        self.source.root = root;
        self.source.inputs = Default::default();
        self.source.methods = methods;
        Ok(result)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Location {
    pub conditions: Vec<crate::condition::Configuration>,
    pub world: Option<Rc<crate::condition::Case>>,
    pub root: SyntaxNode,
    pub node: SyntaxNode,
    pub edition: Edition,
    pub krate: String,
    pub module: String,
    pub parents: Vec<MacroFrame>,
    pub region: Option<Vec<SyntaxElement>>,
    pub declaration: Option<Box<Location>>,
    pub symbol: Option<String>,
    pub receiver_of: Option<Box<Location>>,
}

impl PartialEq for Location {
    fn eq(&self, other: &Self) -> bool {
        self.symbol == other.symbol
            && self.region.is_some() == other.region.is_some()
            && self.krate == other.krate
            && self.module == other.module
            && self.same(other)
            && self.declaration == other.declaration
    }
}

impl Location {
    pub fn available(&self, node: &SyntaxNode) -> bool {
        self.world
            .as_ref()
            .is_none_or(|w| self.ancestry(node).all(|n| w.active(&self.krate, &n)))
    }
    fn into_declaration(self) -> Declaration {
        Declaration {
            location: if self.symbol.is_some() {
                *self.declaration.expect("selected symbol has a declaration")
            } else {
                self
            },
        }
    }

    pub fn file_root(&self) -> &SyntaxNode {
        self.parents.first().map_or(&self.root, |frame| &frame.root)
    }

    pub fn merge(&mut self, other: &Self) -> bool {
        if self != other
            || matches!((&self.receiver_of, &other.receiver_of), (Some(a),Some(b)) if a!=b)
        {
            return false;
        }
        if self.receiver_of.is_none() {
            self.receiver_of.clone_from(&other.receiver_of);
        }
        for condition in &other.conditions {
            if !self.conditions.contains(condition) {
                self.conditions.push(condition.clone());
            }
        }
        true
    }

    pub fn object(&self) -> Option<&SyntaxNode> {
        let Some(region) = &self.region else {
            return Some(&self.node);
        };
        let mut elements = region.iter().filter(|e| !e.kind().is_trivia());
        elements
            .next()?
            .as_node()
            .filter(|_| elements.next().is_none())
    }

    pub fn root(root: SyntaxNode, edition: Edition) -> Self {
        Self {
            conditions: Vec::new(),
            world: None,
            node: root.clone(),
            edition,
            root,
            krate: String::new(),
            module: String::new(),
            parents: Vec::new(),
            region: None,
            declaration: None,
            symbol: None,
            receiver_of: None,
        }
    }

    pub fn at(&self, node: SyntaxNode) -> Self {
        if node == self.node {
            return self.clone();
        }
        let root = node.ancestors().last().unwrap();
        let parents = if root == self.root {
            self.parents.clone()
        } else {
            self.parents
                .iter()
                .position(|frame| frame.root == root)
                .map_or_else(Vec::new, |index| self.parents[..index].to_vec())
        };
        Self {
            region: None,
            declaration: None,
            symbol: None,
            receiver_of: None,
            node,
            root,
            parents,
            krate: self.krate.clone(),
            module: self.module.clone(),
            conditions: self.conditions.clone(),
            world: self.world.clone(),
            edition: self.edition,
        }
    }

    pub(crate) fn offset(&self) -> TextSize {
        self.parents
            .iter()
            .map(|frame| {
                frame.tree.syntax().text_range().start()
                    + TextSize::from(u32::from(!frame.delimited))
            })
            .sum()
    }

    pub fn range(&self) -> TextRange {
        let range = self
            .region
            .as_ref()
            .and_then(|region| {
                Some(
                    region
                        .first()?
                        .text_range()
                        .cover(region.last()?.text_range()),
                )
            })
            .unwrap_or_else(|| self.node.text_range());
        range + self.offset()
    }

    pub fn contains(&self, other: &Self) -> bool {
        self.krate == other.krate
            && self.module == other.module
            && self.file_root() == other.file_root()
            && self.range().contains_range(other.range())
    }

    pub fn same(&self, other: &Self) -> bool {
        self.node.kind() == other.node.kind()
            && self.range() == other.range()
            && self.file_root() == other.file_root()
            && self
                .parents
                .iter()
                .map(|frame| frame.tree.syntax().text_range())
                .eq(other
                    .parents
                    .iter()
                    .map(|frame| frame.tree.syntax().text_range()))
    }

    fn ancestry(&self, node: &SyntaxNode) -> impl Iterator<Item = SyntaxNode> {
        node.ancestors().chain(
            self.parents
                .iter()
                .rev()
                .flat_map(|frame| frame.tree.syntax().ancestors().skip(1)),
        )
    }

    pub fn ancestors(&self) -> Vec<SyntaxNode> {
        self.ancestry(&self.node).collect()
    }

    pub fn matching(
        &self,
        source: &Source,
        matches: impl Fn(&Self, &SyntaxNode) -> bool,
    ) -> Vec<Self> {
        let mut nodes = Vec::new();
        self.any(source, &mut |scope, node| {
            if matches(scope, node) {
                nodes.push(scope.at(node.clone()));
            }
            false
        });
        nodes
    }

    pub fn any(&self, source: &Source, test: &mut impl FnMut(&Self, &SyntaxNode) -> bool) -> bool {
        if let Some(range) = &self.region {
            return range
                .iter()
                .filter_map(SyntaxElement::as_node)
                .any(|n| self.at(n.clone()).any(source, test));
        }
        self.node.descendants().any(|node| {
            test(self, &node)
                || ast::MacroCall::cast(node)
                    .and_then(|call| call.token_tree())
                    .and_then(|tree| self.macro_input(source, tree))
                    .is_some_and(|input| input.any(source, test))
        })
    }

    fn find_at(
        &self,
        source: &Source,
        start: TextSize,
        matches: &impl Fn(&SyntaxNode) -> bool,
    ) -> Option<Self> {
        let byte = TextRange::at(start.checked_sub(self.offset())?, 1.into());
        let nodes = std::iter::successors(Some(self.node.clone()), |node| {
            node.child_or_token_at_range(byte)?.into_node()
        });
        for node in nodes {
            if node.text_range().start() == byte.start() && matches(&node) {
                return Some(self.at(node));
            }
            if let Some(tree) = ast::MacroCall::cast(node).and_then(|call| call.token_tree())
                && tree.syntax().text_range().contains_range(byte)
            {
                return self
                    .macro_input(source, tree)?
                    .find_at(source, start, matches);
            }
        }
        None
    }

    fn macro_input(&self, source: &Source, tree: ast::TokenTree) -> Option<Self> {
        let edition = self.edition;
        let (root, delimited) = source
            .inputs
            .borrow_mut()
            .entry((edition, tree.clone()))
            .or_insert_with(|| {
                let text = tree.to_string();
                let body = text.get(1..text.len().saturating_sub(1))?;
                fragment::file(body, edition)
                    .map(|root| (root, false))
                    .or_else(|_| {
                        fragment::expression(&format!("{{{body}}}"), edition)
                            .or_else(|_| fragment::expression(&format!("({body})"), edition))
                            .map(|expression| (expression.syntax().clone(), true))
                    })
                    .ok()
            })
            .clone()?;
        let mut input = self.at(root);
        input.parents = self.parents.clone();
        input.parents.push(MacroFrame {
            root: self.root.clone(),
            tree,
            delimited,
        });
        Some(input)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MacroFrame {
    pub root: SyntaxNode,
    pub tree: ast::TokenTree,
    pub delimited: bool,
}
