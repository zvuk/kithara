//! Readable admission evidence from the canonical plan, not execution results.

use super::{catalog::Catalog, resolve::Plan};
use crate::ci::lane::select::Fleet;

pub(super) fn render(catalog: &Catalog, plan: &Plan, frontend: Fleet) -> String {
    let identity = &plan.request.identity;
    let mut output = format!(
        "# Complete validation graph\n\nGeneration: `{}`\n\nSource: `{}` at `{}`; recorded base: `{}`.\n\nThis view records selection and admission, not successful execution.\n\n## Selected checks\n\n| Check | Disposition | Dependencies | Expected tree |\n| --- | --- | --- | --- |\n",
        plan.generation, identity.repository, identity.head, identity.base,
    );
    for (id, check) in &plan.checks {
        let owners = plan
            .providers
            .iter()
            .flat_map(|(provider, admissions)| {
                admissions
                    .iter()
                    .filter(|admission| &admission.check == id)
                    .map(move |admission| {
                        let disposition = if *provider == frontend {
                            "local"
                        } else {
                            "delegated"
                        };
                        format!("{disposition}: {provider:?} / {}", admission.pool)
                    })
            })
            .collect::<Vec<_>>()
            .join(", ");
        output.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            cell(id),
            cell(&owners),
            cell(&check.needs.iter().cloned().collect::<Vec<_>>().join(", ")),
            cell(&check.expected_tree),
        ));
    }
    output.push_str("\n## Definitions without admission\n\n| Definition | Reason | Dependencies |\n| --- | --- | --- |\n");
    for (id, definition) in &catalog.checks {
        if plan.checks.values().any(|check| &check.definition == id) {
            continue;
        }
        let reason = if definition.kind.validates() {
            "Not selected by this request"
        } else {
            "Separate execution authority; not validation admission"
        };
        output.push_str(&format!(
            "| {} | {reason} | {} |\n",
            cell(id),
            cell(
                &definition
                    .needs
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    output.push_str("\n## Frozen pool availability\n\n| Pool | Provider | Platform | Admission |\n| --- | --- | --- | --- |\n");
    for (name, pool) in &plan.availability {
        output.push_str(&format!(
            "| {} | {:?} | {} / {} | {} |\n",
            cell(name),
            pool.provider,
            cell(&pool.platform.os),
            cell(&pool.platform.arch),
            if pool.enabled {
                "Enabled; assignment required"
            } else {
                "Disabled; no jobs admitted"
            },
        ));
    }
    output.push_str("\n## Source declarations\n\nBindings below identify source definitions, not provider run receipts.\n\n| Native entrypoint | Logical definitions |\n| --- | --- |\n");
    for (native, definitions) in &catalog.bindings {
        let path = native
            .split_once("::")
            .map_or(native.as_str(), |(path, _)| path);
        output.push_str(&format!(
            "| [{}](https://github.com/{}/blob/{}/{path}) | {} |\n",
            cell(native),
            identity.repository,
            identity.policy_revision,
            cell(&definitions.iter().cloned().collect::<Vec<_>>().join(", ")),
        ));
    }
    output
}

fn cell(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
        .replace('`', "&#96;")
        .replace(['\r', '\n'], " ")
}
