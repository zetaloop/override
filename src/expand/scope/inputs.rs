use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use base_db::{TargetKind, VfsPath};
use ra_ap_syntax::{
    AstNode, SourceFile, SyntaxNode, TextRange, TextSize, ast,
    ast::{HasAttrs, HasName},
};

use super::graph::{File, Unit};
use crate::{Result, Source, condition::Predicate, fragment, resolve};

#[derive(Clone, Debug, Default)]
pub(crate) struct Positions(Vec<TextRange>);

impl Positions {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn model(&self, mut range: TextRange) -> TextRange {
        for inserted in &self.0 {
            if inserted.start() <= range.start() {
                range += inserted.len();
            } else if inserted.start() < range.end() {
                range = TextRange::new(range.start(), range.end() + inserted.len());
            }
        }
        range
    }

    pub(super) fn source(&self, mut range: TextRange) -> Option<TextRange> {
        for &inserted in self.0.iter().rev() {
            if range.start() >= inserted.end() {
                range -= inserted.len();
            } else if range.end() > inserted.start() {
                if !range.contains_range(inserted) || range == inserted {
                    return None;
                }
                range = TextRange::new(range.start(), range.end() - inserted.len());
            }
        }
        Some(range)
    }
}

fn memory(id: usize, src: &Source) -> Unit {
    let mut files = Vec::new();
    let mut module = String::new();
    let mut path = format!("/{id}/lib.rs");
    let root = VfsPath::new_virtual_path(path.clone());
    for part in src.module.split("::").filter(|p| !p.is_empty()) {
        files.push(File {
            path: VfsPath::new_virtual_path(path),
            module: module.clone(),
            conditions: Vec::new(),
            text: None,
            syntax: SourceFile::parse(&format!("pub mod {part};"), src.edition).syntax_node(),
            positions: Default::default(),
        });
        module = child(&module, part);
        path = format!("/{id}/{}.rs", module.replace("::", "/").replace("r#", ""));
    }
    let current = VfsPath::new_virtual_path(path);
    files.push(File {
        path: current.clone(),
        module,
        conditions: Vec::new(),
        text: None,
        syntax: src.root.clone(),
        positions: Default::default(),
    });
    Unit {
        files: files.into(),
        root,
        kind: TargetKind::Lib {
            is_proc_macro: false,
        },
        edition: src.edition,
        world: if id == 0 {
            String::new()
        } else {
            format!("memory:{id}")
        },
        available: Vec::new(),
        fixed: Vec::new(),
        deps: Vec::new(),
        current: Some(current),
    }
}

fn child(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}::{name}")
    }
}

impl Unit {
    fn slots(&self, module: &str) -> Vec<(usize, SyntaxNode)> {
        let mut slots = Vec::new();
        let has_file = self.files.iter().any(|f| f.module == module);
        for (i, file) in self.files.iter().enumerate() {
            if file.module == module {
                slots.push((i, file.syntax.clone()));
                continue;
            }
            let relative = if file.module.is_empty() {
                module
            } else if let Some(p) = module
                .strip_prefix(&file.module)
                .and_then(|p| p.strip_prefix("::"))
            {
                p
            } else {
                continue;
            };
            let mut lists = vec![file.syntax.clone()];
            for name in relative.split("::") {
                lists = lists
                    .into_iter()
                    .flat_map(|list| list.children().filter_map(ast::Module::cast))
                    .filter(|m| {
                        m.name()
                            .is_some_and(|n| resolve::ident(n.text()) == resolve::ident(name))
                    })
                    .filter_map(|m| {
                        m.item_list()
                            .map(|l| l.syntax().clone())
                            .or_else(|| (!has_file).then(|| m.syntax().clone()))
                    })
                    .collect();
            }
            slots.extend(lists.into_iter().map(|list| (i, list)));
        }
        slots
    }

    fn supplement(&mut self, module: &str, items: &SyntaxNode, guard: &str) -> Result<()> {
        if !ast::SourceFile::can_cast(items.kind()) && !ast::ItemList::can_cast(items.kind()) {
            return Ok(()); // Layout descriptions name fields, without declaring Rust items.
        }
        let mut slots = self.slots(module);
        if slots.is_empty() {
            let (parent, name) = module.rsplit_once("::").unwrap_or(("", module));
            let declaration = fragment::file(
                &format!("{guard} pub mod {name} {{\n{items}\n}}"),
                self.edition,
            )?;
            return self.supplement(parent, &declaration, "");
        }
        let mut additions = Vec::new();
        let mut nested = Vec::new();
        for item in items.children().filter_map(ast::Item::cast) {
            if let ast::Item::Module(m) = &item
                && let Some(name) = m.name()
            {
                let path = child(module, name.text());
                if !self.slots(&path).is_empty() {
                    if let Some(list) = m.item_list() {
                        let mut active = guard.to_owned();
                        for p in m
                            .attrs()
                            .filter_map(|a| Predicate::meta(a.meta()?, &mut |a| a))
                        {
                            active.push_str(&format!("#[cfg({})]\n", p.text()));
                        }
                        nested.push((path, list.syntax().clone(), active));
                    }
                    continue;
                }
            }
            additions.push(item);
        }
        slots.sort_by_key(|(i, n)| (*i, std::cmp::Reverse(n.text_range().end())));
        for (i, slot) in slots {
            if slot == *items || slot.text() == items.text() {
                continue;
            }
            let mut extra = String::new();
            for item in &additions {
                if !slot
                    .children()
                    .any(|n| n.kind() == item.syntax().kind() && n.text() == item.syntax().text())
                {
                    extra.push('\n');
                    extra.push_str(guard);
                    extra.push_str(&item.to_string());
                }
            }
            if extra.is_empty() {
                continue;
            }
            extra.push('\n');
            let range = if let Some(semi) =
                ast::Module::cast(slot.clone()).and_then(|m| m.semicolon_token())
            {
                extra = format!("{{{extra}}}");
                semi.text_range()
            } else {
                TextRange::empty(
                    ast::ItemList::cast(slot.clone())
                        .and_then(|l| l.r_curly_token())
                        .map_or_else(|| slot.text_range().end(), |t| t.text_range().start()),
                )
            };
            let file = &mut Rc::make_mut(&mut self.files)[i];
            let mut text = file.syntax.to_string();
            text.replace_range(std::ops::Range::<usize>::from(range), &extra);
            file.positions.0.push(TextRange::at(
                range.start(),
                TextSize::of(extra.as_str()) - range.len(),
            ));
            file.syntax = SourceFile::parse(&text, self.edition).syntax_node();
            file.text = Some(text.into());
        }
        for (path, list, guard) in nested {
            self.supplement(&path, &list, &guard)?;
        }
        Ok(())
    }
}

pub(super) fn assemble(src: &Source, cargo: Option<Vec<Unit>>) -> Result<Vec<Unit>> {
    let mut units = cargo.unwrap_or_else(|| vec![memory(0, src)]);
    let mut seen = HashSet::new();
    let mut memory_ids = HashMap::from([(src as *const Source, 0)]);
    let mut pending = vec![(0, src, false)];
    while let Some((id, src, include_root)) = pending.pop() {
        if !seen.insert((id, src as *const Source)) {
            continue;
        }
        for loc in src.roots().skip(usize::from(!include_root)) {
            units[id].supplement(&loc.module, &loc.root, "")?;
        }
        for (alias, dep) in &src.dependencies {
            let (child, supplement) =
                if let Some((_, target)) = units[id].deps.iter().find(|(a, _)| a == alias) {
                    (*target, memory_ids.get(&Rc::as_ptr(dep)) != Some(target))
                } else if units[id].available.contains(alias) {
                    continue; // Cargo supplies this edge in the configurations that use it.
                } else {
                    let target = *memory_ids.entry(Rc::as_ptr(dep)).or_insert_with(|| {
                        let i = units.len();
                        units.push(memory(i, dep));
                        i
                    });
                    units[id].deps.push((alias.clone(), target));
                    (target, false)
                };
            pending.push((child, dep, supplement));
        }
    }
    Ok(units)
}
