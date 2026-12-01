use ra_ap_syntax::{AstNode, SyntaxNode, ast};

use crate::{Result, Source, source::Location};

#[derive(Default)]
pub(crate) struct Macros {}

pub(crate) enum Scope {}

impl Scope {
    pub fn imports(
        &self,
        _: ra_ap_syntax::TextRange,
        _: &str,
    ) -> Vec<(ra_ap_syntax::TextRange, ast::UseTree)> {
        match *self {}
    }
    pub fn macro_declaration(&self, _: ra_ap_syntax::TextRange) -> Option<ra_ap_syntax::TextRange> {
        match *self {}
    }
    pub fn block_call(
        _: &Source,
        _: &Location,
        _: ra_ap_syntax::TextRange,
        name: &str,
        _: ra_ap_syntax::TextRange,
        calls: &[Location],
    ) -> Result<Option<(&'static str, ra_ap_syntax::TextRange)>> {
        let call = ast::MacroCall::cast(calls[0].node.clone()).unwrap();
        Err(format!("resolving block-local function `{name}` depends on `{}!` at {:?}; enable the `expand` feature",call.path().ok_or("macro call has no path")?,calls[0].range()).into())
    }
    pub fn reference(
        &self,
        _: ra_ap_syntax::TextRange,
        _: &str,
        _: crate::symbol::Namespace,
    ) -> Option<crate::flow::Reference> {
        match *self {}
    }
}

impl Macros {
    pub fn scope(&self) -> Option<&Scope> {
        None
    }
    pub fn load_scope(&mut self, _: &Source, _: &Location) -> Result<bool> {
        Ok(false)
    }
    pub fn exposes_declarations(
        &mut self,
        _: &Source,
        _: usize,
        site: &Location,
        call: &ast::MacroCall,
    ) -> Result<bool> {
        Err(format!(
            "resolving declarations from `{}!` at {:?} requires the `expand` feature",
            call.path().ok_or("macro call has no path")?,
            site.range()
        )
        .into())
    }
    pub fn source_range(
        &self,
        view: usize,
        range: ra_ap_syntax::TextRange,
    ) -> Option<ra_ap_syntax::TextRange> {
        (view == 0).then_some(range)
    }
    pub fn bound<'s>(
        &self,
        source: &'s Source,
        _: usize,
        at: &Location,
        range: ra_ap_syntax::TextRange,
    ) -> Option<&'s crate::resolve::method::Target> {
        source.bound(at, range)
    }

    pub fn parents(&self, _: usize) -> impl Iterator<Item = &Location> + Clone {
        std::iter::empty()
    }

    pub fn expand(
        &mut self,
        _: &Source,
        _: usize,
        _: &Location,
        call: &ast::MacroCall,
        _: Option<&mut crate::flow::Imports>,
    ) -> Result<(usize, SyntaxNode)> {
        Err(format!(
            "control flow depends on `{}!` at {:?}; enable the `expand` feature",
            call.path().ok_or("macro call has no path")?,
            ra_ap_syntax::AstNode::syntax(call).text_range()
        )
        .into())
    }

    pub fn record(&mut self, _: usize, _: Location) {}
    pub fn crossing(&mut self, _: usize, _: &SyntaxNode) {}
}
