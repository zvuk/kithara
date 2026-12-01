use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use syn::{
    Attribute, Expr, ExprLit, ItemMod, Lit, Macro, Meta, Token,
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
};

pub(super) fn inputs(
    checkout: &Path,
    source: &Path,
    env: &BTreeMap<String, String>,
) -> Result<BTreeSet<PathBuf>> {
    let Some(parent) = source.parent() else {
        return Ok(BTreeSet::new());
    };
    let mut seen = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut inputs = BTreeSet::new();
    let mut pending = vec![VisitSource::Enter(source.to_owned(), parent.to_owned())];
    while let Some(task) = pending.pop() {
        let (file, module_dir) = match task {
            VisitSource::Enter(file, module_dir) => (normalize(&file), normalize(&module_dir)),
            VisitSource::Leave(file) => {
                active.remove(&file);
                continue;
            }
        };
        if !file.starts_with(checkout) {
            continue;
        }
        ensure!(
            !active.contains(&file),
            "cycle in Rust source inputs at {}",
            file.display()
        );
        if !seen.insert((file.clone(), module_dir.clone())) {
            continue;
        }
        inputs.insert(file.clone());
        let contents = match fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("read {}", file.display())),
        };
        let Some(file_dir) = file.parent() else {
            continue;
        };
        let mut children = Vec::new();
        let mut scan = Scan {
            env,
            file_dir,
            module_dir,
            path_dir: file_dir.to_owned(),
            module_paths: &mut children,
            inputs: &mut inputs,
        };
        match syn::parse_file(&contents) {
            Ok(file) => scan.visit_file(&file),
            Err(file_error) => match syn::parse_str::<Expr>(&contents) {
                Ok(expression) => scan.visit_expr(&expression),
                Err(_) => {
                    return Err(file_error).with_context(|| format!("parse {}", file.display()));
                }
            },
        }
        if !children.is_empty() {
            active.insert(file.clone());
            pending.push(VisitSource::Leave(file));
            pending.extend(
                children
                    .into_iter()
                    .map(|(file, directory)| VisitSource::Enter(file, directory)),
            );
        }
    }
    inputs.retain(|path| path.starts_with(checkout));
    Ok(inputs)
}

enum VisitSource {
    Enter(PathBuf, PathBuf),
    Leave(PathBuf),
}

struct Scan<'a> {
    env: &'a BTreeMap<String, String>,
    file_dir: &'a Path,
    module_dir: PathBuf,
    path_dir: PathBuf,
    module_paths: &'a mut Vec<(PathBuf, PathBuf)>,
    inputs: &'a mut BTreeSet<PathBuf>,
}

impl Scan<'_> {
    fn visit_body(&mut self, item: &ItemMod, directory: PathBuf) {
        let previous_module = std::mem::replace(&mut self.module_dir, directory.clone());
        let previous_path = std::mem::replace(&mut self.path_dir, directory);
        visit::visit_item_mod(self, item);
        self.path_dir = previous_path;
        self.module_dir = previous_module;
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        let default = self.module_dir.join(item.ident.to_string());
        let (paths, unconditional) = path_attributes(&item.attrs);
        for path in paths {
            let file = self.path_dir.join(path);
            if item.content.is_some() {
                self.visit_body(item, file);
            } else if let Some(parent) = file.parent() {
                self.module_paths.push((file.clone(), parent.to_owned()));
            }
        }
        if unconditional {
            return;
        }
        if item.content.is_some() {
            self.visit_body(item, default);
        } else {
            self.module_paths
                .push((default.with_extension("rs"), default.clone()));
            self.module_paths.push((default.join("mod.rs"), default));
        }
    }

    fn visit_macro(&mut self, item: &'ast Macro) {
        let Some(segment) = item.path.segments.last() else {
            return;
        };
        if matches!(
            segment.ident.to_string().as_str(),
            "include" | "include_str" | "include_bytes"
        ) && let Ok(expression) = syn::parse2::<Expr>(item.tokens.clone())
            && let Some(path) = literal_path(&expression, self.env)
        {
            let path = normalize(&self.file_dir.join(path));
            if segment.ident == "include" {
                self.module_paths.push((path, self.module_dir.clone()));
            } else {
                self.inputs.insert(path);
            }
        }
        visit::visit_macro(self, item);
    }
}

fn path_attributes(attrs: &[Attribute]) -> (Vec<String>, bool) {
    let mut paths = Vec::new();
    let mut unconditional = false;
    for attribute in attrs {
        unconditional |= path_attribute(&attribute.meta, &mut paths);
    }
    (paths, unconditional)
}

fn path_attribute(meta: &Meta, paths: &mut Vec<String>) -> bool {
    if let Meta::NameValue(pair) = meta
        && pair.path.is_ident("path")
        && let Expr::Lit(ExprLit {
            lit: Lit::Str(path),
            ..
        }) = &pair.value
    {
        paths.push(path.value());
        return true;
    }
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
        && let Ok(parts) =
            Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
    {
        for nested in parts.iter().skip(1) {
            path_attribute(nested, paths);
        }
    }
    false
}

fn literal_path(expr: &Expr, env: &BTreeMap<String, String>) -> Option<String> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(path),
            ..
        }) => Some(path.value()),
        Expr::Macro(item) if item.mac.path.is_ident("env") => {
            let key = syn::parse2::<syn::LitStr>(item.mac.tokens.clone()).ok()?;
            env.get(&key.value()).cloned()
        }
        Expr::Macro(item) if item.mac.path.is_ident("concat") => {
            let parts = Punctuated::<Expr, Token![,]>::parse_terminated
                .parse2(item.mac.tokens.clone())
                .ok()?;
            parts.iter().map(|part| literal_path(part, env)).collect()
        }
        _ => None,
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            component => clean.push(component),
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_include_is_a_diagnostic_instead_of_an_unbounded_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let input = root.join("lib.rs");
        fs::write(&input, r#"mod child { include!("lib.rs"); }"#).unwrap();
        let error = inputs(root, &input, &BTreeMap::new()).unwrap_err();
        assert!(error.to_string().contains("cycle in Rust source inputs"));
    }

    #[test]
    fn follows_module_paths_conditional_paths_and_include_macros() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("nest")).unwrap();
        fs::write(
            root.join("lib.rs"),
            r#"
            mod normal;
            #[path = "special.rs"] mod special;
            #[cfg_attr(windows, path = "alternate.rs")] mod conditional;
            include!("included.rs");
            const EXTERNAL: &[u8] = include_bytes!(env!("K"));
            const NUMBER: usize = include!("number.expr");
            "#,
        )
        .unwrap();
        for (target, text) in [
            ("normal.rs", "#[path = \"inside.rs\"] mod child;"),
            ("inside.rs", ""),
            ("special.rs", "mod child;"),
            ("child.rs", ""),
            ("alternate.rs", ""),
            ("conditional.rs", ""),
            (
                "included.rs",
                r#"const FIXTURE: &str = include_str!("nest/data.txt");"#,
            ),
            ("number.expr", "41 + 1"),
        ] {
            fs::write(root.join(target), text).unwrap();
        }
        let files = inputs(
            root,
            &root.join("lib.rs"),
            &BTreeMap::from([("K".into(), "runtime.dat".into())]),
        )
        .unwrap();
        for found in [
            "normal.rs",
            "inside.rs",
            "special.rs",
            "child.rs",
            "alternate.rs",
            "conditional.rs",
            "included.rs",
            "runtime.dat",
            "number.expr",
            "nest/data.txt",
        ] {
            assert!(
                files.contains(&root.join(found)),
                "missing {found}: {files:?}"
            );
        }
    }
}
