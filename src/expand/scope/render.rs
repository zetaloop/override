use std::fmt;

use hir::{DisplayTarget, HirDisplay, HirWrite, Type};
use hir_def::{ModuleDefId, ModuleId, TraitId, find_path::FindPathConfig};
use ra_ap_syntax::{AstNode, ast};

use super::Db;

pub(super) fn ty<'db>(db: &'db Db, module: ModuleId, ty: &Type<'db>) -> Option<String> {
    let mut text = ty.display_source_code(db, module, false).ok()?;
    let krate = module.krate(db);
    let edition = krate.data(db).edition;
    let syntax = crate::fragment::ty(&text, edition).ok()?;
    let mut bounds = syntax
        .syntax()
        .descendants()
        .filter_map(ast::TypeBound::cast)
        .filter_map(|b| b.ty())
        .filter_map(|t| match t {
            ast::Type::PathType(t) => t.path()?.segment()?.name_ref(),
            _ => None,
        })
        .peekable();
    if bounds.peek().is_none() {
        return Some(text);
    }
    // RA emits bare trait names in bounds but preserves their declaration IDs as display links.
    let mut links = Links(Vec::new());
    ty.display_truncated(db, None, DisplayTarget::from_crate(db, krate))
        .write_to(&mut links)
        .ok()?;
    let mut links = links.0.into_iter();
    let mut edits = Vec::new();
    for name in bounds {
        let trait_ = hir::Trait::from(links.next()?);
        if trait_.name(db).as_str() != crate::resolve::ident(name.text()) {
            return None;
        }
        let path = hir::Module::from(module).find_path(
            db,
            hir::ModuleDef::Trait(trait_),
            FindPathConfig {
                prefer_no_std: super::crate_def_map(db, krate).is_no_std(),
                prefer_prelude: false,
                prefer_absolute: true,
                allow_unstable: false,
            },
        )?;
        let path = path.display(db, edition).to_string();
        edits.push((
            name.syntax().text_range() - syntax.syntax().text_range().start(),
            path,
        ));
    }
    for (range, path) in edits.into_iter().rev() {
        text.replace_range(std::ops::Range::<usize>::from(range), &path);
    }
    Some(text)
}

struct Links(Vec<TraitId>);

impl fmt::Write for Links {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        Ok(())
    }
}

impl HirWrite for Links {
    fn start_location_link(&mut self, def: ModuleDefId) {
        if let ModuleDefId::TraitId(t) = def {
            self.0.push(t);
        }
    }
}
