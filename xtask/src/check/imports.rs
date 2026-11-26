use std::collections::{BTreeMap, BTreeSet};
use syn::{Item, ItemMod, Path, Stmt, UseTree, ext::IdentExt};

pub(super) struct Imports<'source> {
    scopes: Vec<Scope>,
    modules: BTreeMap<(usize, usize), usize>,
    file_module: Option<Vec<&'source str>>,
    current: usize,
}

struct Scope {
    bindings: BTreeMap<String, Binding>,
    parent: Option<usize>,
    module: usize,
    name: Option<String>,
}

enum Binding {
    Import {
        absolute: bool,
        segments: Vec<String>,
    },
    Type {
        absolute: bool,
        segments: Vec<String>,
    },
    Module(usize),
}

impl<'source> Imports<'source> {
    pub(super) fn file(path: &'source str, items: &[Item]) -> Self {
        let mut imports = Self {
            scopes: Vec::new(),
            modules: BTreeMap::new(),
            file_module: file_module(path),
            current: 0,
        };
        imports.add_scope(None, true, None, items.iter());
        imports
    }

    pub(super) fn enter_module(&mut self, module: &ItemMod) {
        let start = module.ident.span().start();
        self.current = self.modules[&(start.line, start.column)];
    }

    pub(super) fn enter_block(&mut self, block: &syn::Block) {
        self.current = self.add_scope(
            Some(self.current),
            false,
            None,
            block.stmts.iter().filter_map(|stmt| match stmt {
                Stmt::Item(item) => Some(item),
                _ => None,
            }),
        );
    }

    pub(super) fn leave_scope(&mut self) {
        self.current = self.scopes[self.current].parent.expect("nested scope");
    }

    pub(super) fn resolve(&self, path: &Path) -> Vec<String> {
        self.resolve_in_scope(path, false).0
    }

    pub(super) fn module_path(&self, crate_name: &str) -> Vec<String> {
        self.module_at(crate_name, self.current)
    }

    pub(super) fn qualify(
        &self,
        path: &Path,
        crate_name: &str,
        extern_crates: &[&str],
    ) -> Vec<String> {
        let (mut segments, scope, absolute) = self.resolve_in_scope(path, true);
        if absolute || extern_crates.contains(&segments[0].as_str()) {
            return segments;
        }
        let mut module = self.module_at(crate_name, scope);
        match segments[0].as_str() {
            "crate" => {
                module.truncate(1);
                segments.remove(0);
            }
            "self" => {
                segments.remove(0);
            }
            "super" => {
                let parents = segments.iter().take_while(|name| *name == "super").count();
                if parents >= module.len() {
                    return segments;
                }
                module.truncate(module.len() - parents);
                segments.drain(..parents);
            }
            _ => {}
        }
        module.extend(segments);
        module
    }

    fn module_at(&self, crate_name: &str, scope: usize) -> Vec<String> {
        let mut module = self.scopes[scope].module;
        let mut nested = Vec::new();
        while let Some(name) = &self.scopes[module].name {
            nested.push(name.clone());
            module = self.scopes[self.scopes[module].parent.expect("inline module parent")].module;
        }
        let mut path = vec![crate_name.to_owned()];
        if let Some(file_module) = &self.file_module {
            path.extend(file_module.iter().map(|name| (*name).to_owned()));
        }
        path.extend(nested.into_iter().rev());
        path
    }

    fn resolve_in_scope(&self, path: &Path, types: bool) -> (Vec<String>, usize, bool) {
        let mut segments = path_segments(path);
        let mut absolute = path.leading_colon.is_some();
        let mut scope = self.current;
        let mut visited = BTreeSet::new();
        while !absolute
            && let Some((index, declared_in, binding)) = self.binding(&segments, scope, types)
        {
            let (target_absolute, target) = match binding {
                Binding::Import { absolute, segments } => (*absolute, segments),
                Binding::Type { absolute, segments } if types => (*absolute, segments),
                _ => break,
            };
            let name = &segments[index];
            if !visited.insert((declared_in, name.clone())) {
                break;
            }
            let terminal = index == 0 && target.first() == Some(name);
            segments.splice(..=index, target.iter().cloned());
            absolute = target_absolute;
            scope = declared_in;
            if terminal {
                break;
            }
        }
        (segments, scope, absolute)
    }

    fn binding(
        &self,
        segments: &[String],
        scope: usize,
        include_types: bool,
    ) -> Option<(usize, usize, &Binding)> {
        let mut module = self.scopes[scope].module;
        let (mut index, mut declared_in) = match segments.first()?.as_str() {
            "self" => (1, module),
            "super" => {
                let parents = segments.iter().take_while(|name| *name == "super").count();
                for _ in 0..parents {
                    module = self.scopes[self.scopes[module].parent?].module;
                }
                (parents, module)
            }
            "crate" => {
                let file_module = self.file_module.as_ref()?;
                let offset = 1 + file_module.len();
                if segments.get(1..offset)? != file_module.as_slice() {
                    return None;
                }
                (offset, 0)
            }
            _ => (0, scope),
        };
        let mut binding = loop {
            let scope = &self.scopes[declared_in];
            if let Some(binding) = scope.bindings.get(segments.get(index)?)
                && (include_types || !matches!(binding, Binding::Type { .. }))
            {
                break binding;
            }
            if declared_in == scope.module {
                return None;
            }
            declared_in = scope.parent?;
        };
        while let Binding::Module(module) = binding {
            declared_in = *module;
            index += 1;
            binding = self.scopes[declared_in]
                .bindings
                .get(segments.get(index)?)?;
        }
        Some((index, declared_in, binding))
    }

    fn add_scope<'ast>(
        &mut self,
        parent: Option<usize>,
        module_scope: bool,
        name: Option<String>,
        items: impl Iterator<Item = &'ast Item>,
    ) -> usize {
        let index = self.scopes.len();
        let module = if module_scope {
            index
        } else {
            self.scopes[parent.expect("block scope parent")].module
        };
        self.scopes.push(Scope {
            bindings: BTreeMap::new(),
            parent,
            module,
            name,
        });
        let mut bindings = BTreeMap::new();
        for item in items {
            let (ident, binding) = match item {
                Item::Use(item) => {
                    use_paths(item, |path, name| {
                        if let Some(name) = name {
                            bindings.insert(
                                name.unraw().to_string(),
                                Binding::Import {
                                    absolute: path.leading_colon.is_some(),
                                    segments: path_segments(path),
                                },
                            );
                        }
                    });
                    continue;
                }
                Item::ExternCrate(item) => (
                    item.rename.as_ref().map_or(&item.ident, |(_, alias)| alias),
                    Binding::Import {
                        absolute: true,
                        segments: vec![item.ident.unraw().to_string()],
                    },
                ),
                Item::Mod(item) => {
                    let Some((_, items)) = &item.content else {
                        continue;
                    };
                    let child = self.add_scope(
                        Some(index),
                        true,
                        Some(item.ident.unraw().to_string()),
                        items.iter(),
                    );
                    let start = item.ident.span().start();
                    self.modules.insert((start.line, start.column), child);
                    (&item.ident, Binding::Module(child))
                }
                Item::Type(item) => {
                    let Some(target) = type_path(&item.ty) else {
                        continue;
                    };
                    if target.qself.is_some() {
                        continue;
                    }
                    (
                        &item.ident,
                        Binding::Type {
                            absolute: target.path.leading_colon.is_some(),
                            segments: path_segments(&target.path),
                        },
                    )
                }
                _ => continue,
            };
            bindings.insert(ident.unraw().to_string(), binding);
        }
        self.scopes[index].bindings = bindings;
        index
    }
}

fn path_segments(path: &Path) -> Vec<String> {
    path.segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string())
        .collect()
}

pub(super) fn type_path(mut ty: &syn::Type) -> Option<&syn::TypePath> {
    loop {
        match ty {
            syn::Type::Paren(paren) => ty = &paren.elem,
            syn::Type::Group(group) => ty = &group.elem,
            syn::Type::Path(path) => return Some(path),
            _ => return None,
        }
    }
}

fn file_module(path: &str) -> Option<Vec<&str>> {
    let path = path.strip_suffix(".rs")?;
    if let Some((_, relative)) = path.split_once("/src/") {
        let mut parts: Vec<_> = relative.split('/').collect();
        match parts.as_slice() {
            ["lib" | "main"] | ["bin", _] | ["bin", _, "main"] => parts.clear(),
            [.., "mod"] => {
                parts.pop();
            }
            _ => {}
        }
        Some(parts)
    } else if matches!(
        path.split('/').collect::<Vec<_>>().as_slice(),
        ["crates", _, "tests", _] | ["xtask", "tests", _] | ["tests", _]
    ) {
        Some(Vec::new())
    } else {
        None
    }
}

pub(super) fn use_paths(item: &syn::ItemUse, mut visit: impl FnMut(&Path, Option<&syn::Ident>)) {
    fn walk(tree: &UseTree, path: &mut Path, visit: &mut impl FnMut(&Path, Option<&syn::Ident>)) {
        let (name, alias) = match tree {
            UseTree::Path(part) => {
                path.segments.push(part.ident.clone().into());
                walk(&part.tree, path, visit);
                path.segments.pop();
                path.segments.pop_punct();
                return;
            }
            UseTree::Group(group) => {
                for entry in &group.items {
                    walk(entry, path, visit);
                }
                return;
            }
            UseTree::Glob(_) => (None, None),
            UseTree::Name(part) if part.ident == "self" => {
                if let Some(segment) = path.segments.last() {
                    visit(path, Some(&segment.ident));
                }
                return;
            }
            UseTree::Name(part) => (Some(&part.ident), Some(&part.ident)),
            UseTree::Rename(part) => (Some(&part.ident), Some(&part.rename)),
        };
        if let Some(name) = name.filter(|name| *name != "self") {
            path.segments.push(name.clone().into());
            visit(path, alias);
            path.segments.pop();
            path.segments.pop_punct();
        } else if !path.segments.is_empty() {
            visit(path, alias);
        }
    }

    walk(
        &item.tree,
        &mut Path {
            leading_colon: item.leading_colon,
            segments: Default::default(),
        },
        &mut visit,
    );
}
