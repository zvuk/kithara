use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use toml::{Table, Value};

use super::config::{load_config, validate_relative_path};
use crate::consts::PROJECT_CONFIG_REL;

pub(super) fn load(workspace_root: &Path) -> Result<Table> {
    let (path, root) = read_root(workspace_root)?;
    let directory = path.parent().context("project config directory")?;
    compose(root, |include| {
        let fragment = directory.join(include);
        check_path(&fragment)?;
        fs::read_to_string(&fragment)
            .with_context(|| format!("read project config fragment: {}", fragment.display()))
    })
}

pub(super) fn input_paths(workspace_root: &Path) -> Result<BTreeSet<String>> {
    let (_, mut root) = read_root(workspace_root)?;
    let mut paths = BTreeSet::from([PROJECT_CONFIG_REL.to_owned()]);
    let (directory, _) = PROJECT_CONFIG_REL
        .rsplit_once('/')
        .context("project config directory")?;
    for include in includes(&mut root)? {
        paths.insert(format!("{directory}/{include}"));
    }
    Ok(paths)
}

fn read_root(workspace_root: &Path) -> Result<(PathBuf, Table)> {
    let path = workspace_root.join(PROJECT_CONFIG_REL);
    if !path.try_exists()? {
        return Ok((path, Table::new()));
    }
    let resolved = workspace_root.canonicalize()?.join(PROJECT_CONFIG_REL);
    check_path(&resolved).with_context(|| format!("read project config: {}", path.display()))?;
    let root = load_config(&path, "project config", |_| Ok(()))?;
    Ok((resolved, root))
}

fn check_path(path: &Path) -> Result<()> {
    let resolved = path
        .canonicalize()
        .with_context(|| format!("resolve project config path: {}", path.display()))?;
    ensure!(
        resolved == path,
        "project config path crosses a symlink: {}",
        path.display()
    );
    ensure!(resolved.is_file(), "expected a file: {}", path.display());
    Ok(())
}

fn includes(root: &mut Table) -> Result<Vec<String>> {
    let paths: Vec<String> = root
        .remove("include")
        .map(Value::try_into)
        .transpose()
        .context("project config include must be an array of paths")?
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    for path in &paths {
        ensure!(
            !path.contains(['\\', ':', '\0'])
                && path
                    .split('/')
                    .all(|part| !part.is_empty() && !part.ends_with(['.', ' '])),
            "project config include must be a safe relative path: {path}"
        );
        validate_relative_path("project config include", path)?;
        ensure!(
            seen.insert(path),
            "duplicate project config include: {path}"
        );
    }
    Ok(paths)
}

pub(super) fn compose<F>(mut root: Table, mut read: F) -> Result<Table>
where
    F: FnMut(&str) -> Result<String>,
{
    for include in includes(&mut root)? {
        let text =
            read(&include).with_context(|| format!("read project config fragment: {include}"))?;
        let fragment: Table = toml::from_str(&text)
            .with_context(|| format!("parse project config fragment: {include}"))?;
        ensure!(
            !fragment.contains_key("include"),
            "project config fragments cannot include other files: {include}"
        );
        merge(&mut root, fragment, "")
            .with_context(|| format!("merge project config fragment: {include}"))?;
    }
    Ok(root)
}

fn merge(target: &mut Table, source: Table, prefix: &str) -> Result<()> {
    for (key, value) in source {
        let Some(existing) = target.get_mut(&key) else {
            target.insert(key, value);
            continue;
        };
        let name = if prefix.is_empty() {
            key
        } else {
            format!("{prefix}.{key}")
        };
        match (existing, value) {
            (Value::Table(left), Value::Table(right)) => merge(left, right, &name)?,
            _ => bail!("duplicate project config key `{name}`"),
        }
    }
    Ok(())
}
