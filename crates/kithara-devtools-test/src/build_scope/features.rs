use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cargo_metadata::{Dependency, DependencyKind, Metadata, Package};

#[derive(Default)]
pub(super) struct EnabledFeatures {
    active: BTreeSet<(String, String)>,
    optional_deps: BTreeSet<(String, String)>,
    active_packages: BTreeSet<String>,
}

impl EnabledFeatures {
    pub(super) fn has(&self, package: &str, feature: &str) -> bool {
        self.active
            .contains(&(package.to_owned(), feature.to_owned()))
            || self
                .optional_deps
                .contains(&(package.to_owned(), feature.to_owned()))
    }
}

pub(super) fn enabled_features(
    metadata: &Metadata,
    selected: &[&Package],
    lane_features: &[String],
    passthrough: &[String],
) -> EnabledFeatures {
    let by_name: BTreeMap<&str, &Package> = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let (caller_features, no_default_features) = caller_feature_flags(passthrough);
    let mut state = EnabledFeatures::default();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let mut dep_queue: VecDeque<String> = VecDeque::new();

    for package in selected {
        let name = package.name.to_string();
        if state.active_packages.insert(name.clone()) {
            dep_queue.push_back(name.clone());
        }
        if !no_default_features && package.features.contains_key("default") {
            enqueue_feature(&mut state.active, &mut queue, &name, "default");
        }
    }

    for feature in lane_features.iter().chain(&caller_features) {
        seed_requested_feature(&by_name, selected, feature, &mut state.active, &mut queue);
    }

    let selected_names: BTreeSet<&str> = selected
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    propagate_features(
        &by_name,
        &selected_names,
        &mut state,
        &mut queue,
        &mut dep_queue,
    );
    state
}

fn seed_requested_feature(
    by_name: &BTreeMap<&str, &Package>,
    selected: &[&Package],
    feature: &str,
    active: &mut BTreeSet<(String, String)>,
    queue: &mut VecDeque<(String, String)>,
) {
    if let Some((pkg, feat)) = feature.split_once('/') {
        if let Some(target) = by_name.get(pkg)
            && target.features.contains_key(feat)
        {
            enqueue_feature(active, queue, pkg, feat);
        }
        return;
    }
    for package in selected {
        if package.features.contains_key(feature) {
            enqueue_feature(active, queue, package.name.as_str(), feature);
        }
    }
}

fn propagate_features(
    by_name: &BTreeMap<&str, &Package>,
    selected_names: &BTreeSet<&str>,
    state: &mut EnabledFeatures,
    queue: &mut VecDeque<(String, String)>,
    dep_queue: &mut VecDeque<String>,
) {
    let mut weak_edges: Vec<(String, String)> = Vec::new();
    loop {
        let mut progressed = drain_dep_queue(by_name, selected_names, state, queue, dep_queue);
        progressed |= drain_feature_queue(by_name, state, queue, dep_queue, &mut weak_edges);
        let mut pending_weak = Vec::new();
        for (target_pkg, target_feat) in weak_edges.drain(..) {
            if state.active_packages.contains(&target_pkg) {
                progressed |= enqueue_feature(&mut state.active, queue, &target_pkg, &target_feat);
            } else {
                pending_weak.push((target_pkg, target_feat));
            }
        }
        weak_edges = pending_weak;
        if !progressed {
            break;
        }
    }
}

fn drain_dep_queue(
    by_name: &BTreeMap<&str, &Package>,
    selected_names: &BTreeSet<&str>,
    state: &mut EnabledFeatures,
    queue: &mut VecDeque<(String, String)>,
    dep_queue: &mut VecDeque<String>,
) -> bool {
    let mut progressed = false;
    while let Some(pkg_name) = dep_queue.pop_front() {
        let Some(package) = by_name.get(pkg_name.as_str()) else {
            continue;
        };
        let include_dev = selected_names.contains(pkg_name.as_str());
        for dep in &package.dependencies {
            if dep.path.is_none() || dep.optional {
                continue;
            }
            if dep.kind == DependencyKind::Development && !include_dev {
                continue;
            }
            progressed |= activate_dep(by_name, dep, state, queue, dep_queue);
        }
    }
    progressed
}

fn drain_feature_queue(
    by_name: &BTreeMap<&str, &Package>,
    state: &mut EnabledFeatures,
    queue: &mut VecDeque<(String, String)>,
    dep_queue: &mut VecDeque<String>,
    weak_edges: &mut Vec<(String, String)>,
) -> bool {
    let mut progressed = false;
    while let Some((pkg_name, feat_name)) = queue.pop_front() {
        let Some(package) = by_name.get(pkg_name.as_str()) else {
            continue;
        };
        let Some(entries) = package.features.get(&feat_name) else {
            continue;
        };
        for entry in entries {
            progressed |=
                apply_feature_entry(by_name, package, entry, state, queue, dep_queue, weak_edges);
        }
    }
    progressed
}

fn apply_feature_entry(
    by_name: &BTreeMap<&str, &Package>,
    package: &Package,
    entry: &str,
    state: &mut EnabledFeatures,
    queue: &mut VecDeque<(String, String)>,
    dep_queue: &mut VecDeque<String>,
    weak_edges: &mut Vec<(String, String)>,
) -> bool {
    if let Some(dep_name) = entry.strip_prefix("dep:") {
        let mut changed = state
            .optional_deps
            .insert((package.name.to_string(), dep_name.to_owned()));
        for dep in matching_deps(package, dep_name) {
            changed |= activate_dep(by_name, dep, state, queue, dep_queue);
        }
        return changed;
    }
    if let Some((dep_key, dep_feat)) = entry.split_once('/') {
        let (dep_name, weak) = dep_key
            .strip_suffix('?')
            .map_or((dep_key, false), |name| (name, true));
        let mut changed = false;
        for dep in matching_deps(package, dep_name) {
            if dep.path.is_none() || !by_name.contains_key(dep.name.as_str()) {
                continue;
            }
            if weak {
                weak_edges.push((dep.name.clone(), dep_feat.to_owned()));
            } else {
                changed |= activate_dep(by_name, dep, state, queue, dep_queue);
                changed |= enqueue_feature(&mut state.active, queue, &dep.name, dep_feat);
            }
        }
        return changed;
    }
    if package.features.contains_key(entry) {
        return enqueue_feature(&mut state.active, queue, package.name.as_str(), entry);
    }
    let mut changed = state
        .optional_deps
        .insert((package.name.to_string(), entry.to_owned()));
    for dep in matching_deps(package, entry) {
        if dep.optional {
            changed |= activate_dep(by_name, dep, state, queue, dep_queue);
        }
    }
    changed
}

fn activate_dep(
    by_name: &BTreeMap<&str, &Package>,
    dep: &Dependency,
    state: &mut EnabledFeatures,
    queue: &mut VecDeque<(String, String)>,
    dep_queue: &mut VecDeque<String>,
) -> bool {
    let Some(target) = by_name.get(dep.name.as_str()) else {
        return false;
    };
    let mut changed = false;
    if state.active_packages.insert(dep.name.clone()) {
        dep_queue.push_back(dep.name.clone());
        changed = true;
    }
    if dep.uses_default_features && target.features.contains_key("default") {
        changed |= enqueue_feature(&mut state.active, queue, &dep.name, "default");
    }
    for feat in &dep.features {
        if target.features.contains_key(feat) {
            changed |= enqueue_feature(&mut state.active, queue, &dep.name, feat);
        }
    }
    changed
}

fn matching_deps<'a>(
    package: &'a Package,
    dep_key: &'a str,
) -> impl Iterator<Item = &'a Dependency> {
    package
        .dependencies
        .iter()
        .filter(move |dep| dep.rename.as_deref().unwrap_or(dep.name.as_str()) == dep_key)
}

fn enqueue_feature(
    active: &mut BTreeSet<(String, String)>,
    queue: &mut VecDeque<(String, String)>,
    pkg: &str,
    feat: &str,
) -> bool {
    let pair = (pkg.to_owned(), feat.to_owned());
    if active.insert(pair.clone()) {
        queue.push_back(pair);
        true
    } else {
        false
    }
}

fn caller_feature_flags(args: &[String]) -> (Vec<String>, bool) {
    let mut features = Vec::new();
    let mut no_default = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--no-default-features" {
            no_default = true;
        } else if matches!(arg.as_str(), "-F" | "--features") {
            if let Some(value) = iter.next() {
                features.extend(split_feature_list(value));
            }
        } else if let Some(value) = arg
            .strip_prefix("--features=")
            .or_else(|| arg.strip_prefix("-F="))
        {
            features.extend(split_feature_list(value));
        }
    }
    (features, no_default)
}

fn split_feature_list(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
}

/// Project lane features from the original package set onto the narrowed
/// package set so Cargo receives only valid features while preserving feature
/// forwarding from dropped facade/umbrella packages.
pub(super) fn project_features(
    metadata: &Metadata,
    orig_packages: &[&Package],
    selected_pkgs: &BTreeSet<String>,
    lane_features: &[String],
) -> Vec<String> {
    let by_name: BTreeMap<&str, &Package> = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let selected_vec: Vec<&Package> = orig_packages
        .iter()
        .copied()
        .filter(|package| selected_pkgs.contains(package.name.as_str()))
        .collect();
    let scope = AddressableDeps::collect(&by_name, &selected_vec, selected_pkgs);

    let mut kept: BTreeSet<String> = BTreeSet::new();
    let mut projected_candidates: BTreeSet<(String, String)> = BTreeSet::new();

    for feature in lane_features {
        if let Some((pkg, feat)) = feature.split_once('/') {
            project_qualified(
                &by_name,
                &scope,
                feature,
                pkg,
                feat,
                &mut kept,
                &mut projected_candidates,
            );
        } else {
            if selected_vec
                .iter()
                .any(|package| package.features.contains_key(feature))
            {
                kept.insert(feature.clone());
            }
            for dropped in orig_packages {
                if !selected_pkgs.contains(dropped.name.as_str())
                    && dropped.features.contains_key(feature)
                {
                    expand_into_addressable(
                        &by_name,
                        dropped.name.as_str(),
                        feature,
                        &scope.required,
                        &mut projected_candidates,
                    );
                }
            }
        }
    }

    let kept_vec: Vec<String> = kept.iter().cloned().collect();
    let already_enabled = enabled_features(metadata, &selected_vec, &kept_vec, &[]);
    for (target_pkg, target_feat) in projected_candidates {
        if !already_enabled.has(&target_pkg, &target_feat) {
            kept.insert(format!("{target_pkg}/{target_feat}"));
        }
    }
    kept.into_iter().collect()
}

struct AddressableDeps {
    all: BTreeSet<String>,
    required: BTreeSet<String>,
    external: BTreeSet<String>,
}

impl AddressableDeps {
    fn collect(
        by_name: &BTreeMap<&str, &Package>,
        selected_vec: &[&Package],
        selected_pkgs: &BTreeSet<String>,
    ) -> Self {
        let mut all = selected_pkgs.clone();
        let mut required = selected_pkgs.clone();
        let mut external = BTreeSet::new();
        for package in selected_vec {
            for dep in &package.dependencies {
                let dep_key = dep.rename.as_deref().unwrap_or(dep.name.as_str());
                if dep.path.is_some() && by_name.contains_key(dep.name.as_str()) {
                    all.insert(dep.name.clone());
                    if !dep.optional {
                        required.insert(dep.name.clone());
                    }
                } else {
                    external.insert(dep_key.to_owned());
                }
            }
        }
        Self {
            all,
            required,
            external,
        }
    }
}

fn project_qualified(
    by_name: &BTreeMap<&str, &Package>,
    scope: &AddressableDeps,
    feature: &str,
    pkg: &str,
    feat: &str,
    kept: &mut BTreeSet<String>,
    projected: &mut BTreeSet<(String, String)>,
) {
    if scope.all.contains(pkg)
        && by_name
            .get(pkg)
            .is_some_and(|package| package.features.contains_key(feat))
    {
        kept.insert(feature.to_owned());
    } else if by_name.contains_key(pkg) {
        expand_into_addressable(by_name, pkg, feat, &scope.required, projected);
    } else if scope.external.contains(pkg) {
        kept.insert(feature.to_owned());
    }
}

fn expand_into_addressable(
    by_name: &BTreeMap<&str, &Package>,
    root_pkg: &str,
    root_feat: &str,
    required_addressable: &BTreeSet<String>,
    out: &mut BTreeSet<(String, String)>,
) {
    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let start = (root_pkg.to_owned(), root_feat.to_owned());
    visited.insert(start.clone());
    queue.push_back(start);

    while let Some((pkg_name, feat_name)) = queue.pop_front() {
        let Some(package) = by_name.get(pkg_name.as_str()) else {
            continue;
        };
        let Some(entries) = package.features.get(&feat_name) else {
            continue;
        };
        for entry in entries {
            expand_entry(
                by_name,
                package,
                entry,
                required_addressable,
                &mut visited,
                &mut queue,
                out,
            );
        }
    }
}

fn expand_entry(
    by_name: &BTreeMap<&str, &Package>,
    package: &Package,
    entry: &str,
    required_addressable: &BTreeSet<String>,
    visited: &mut BTreeSet<(String, String)>,
    queue: &mut VecDeque<(String, String)>,
    out: &mut BTreeSet<(String, String)>,
) {
    if entry.starts_with("dep:") {
        return;
    }
    if let Some((dep_key, dep_feat)) = entry.split_once('/') {
        let dep_name = dep_key.strip_suffix('?').unwrap_or(dep_key);
        for dep in matching_deps(package, dep_name) {
            if dep.path.is_none() {
                continue;
            }
            let Some(target) = by_name.get(dep.name.as_str()) else {
                continue;
            };
            if !target.features.contains_key(dep_feat) {
                continue;
            }
            if required_addressable.contains(dep.name.as_str()) {
                out.insert((dep.name.clone(), dep_feat.to_owned()));
            } else {
                let next = (dep.name.clone(), dep_feat.to_owned());
                if visited.insert(next.clone()) {
                    queue.push_back(next);
                }
            }
        }
    } else if package.features.contains_key(entry) {
        let next = (package.name.to_string(), entry.to_owned());
        if visited.insert(next.clone()) {
            queue.push_back(next);
        }
    }
}
