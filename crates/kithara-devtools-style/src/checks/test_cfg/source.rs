use std::ops::Range;

use kithara_test_args::TestArgs;
use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use quote::quote;
use syn::Meta;

pub(super) struct Finding {
    pub(super) line: usize,
    gates: Vec<(Span, Group)>,
    harness: Group,
}

/// Tokens retain macro templates and skip strings and comments.
pub(super) fn inspect(source: &str) -> Vec<Finding> {
    let Ok(tokens) = source.parse() else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    inspect_tokens(tokens, &mut findings);
    findings
}

/// Macro arguments are opaque. Only inspect the bodies of macro rules.
fn inspect_tokens(tokens: TokenStream, findings: &mut Vec<Finding>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut index = 0;
    while index < tokens.len() {
        let mut attributes = Vec::new();
        while let (Some(TokenTree::Punct(hash)), Some(TokenTree::Group(group))) =
            (tokens.get(index), tokens.get(index + 1))
        {
            if hash.as_char() != '#' || group.delimiter() != Delimiter::Bracket {
                break;
            }
            attributes.push((hash.span(), group.clone()));
            index += 2;
        }
        if !attributes.is_empty() {
            inspect_attributes(&attributes, findings);
        }
        if let Some(
            [
                TokenTree::Ident(keyword),
                TokenTree::Punct(bang),
                TokenTree::Ident(_),
                TokenTree::Group(body),
                ..,
            ],
        ) = tokens.get(index..)
            && keyword == "macro_rules"
            && bang.as_char() == '!'
        {
            inspect_macro_rules(body.stream(), findings);
            index += 4;
            continue;
        }
        if let Some([TokenTree::Punct(bang), TokenTree::Group(_), ..]) = tokens.get(index..)
            && bang.as_char() == '!'
        {
            index += 2;
            continue;
        }
        if let Some(TokenTree::Group(group)) = tokens.get(index) {
            inspect_tokens(group.stream(), findings);
        }
        index += 1;
    }
}

/// Matchers describe input tokens. Only expansion bodies contain emitted code.
fn inspect_macro_rules(tokens: TokenStream, findings: &mut Vec<Finding>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    for rule in tokens.windows(4) {
        if let [
            TokenTree::Group(_),
            TokenTree::Punct(equal),
            TokenTree::Punct(arrow),
            TokenTree::Group(body),
        ] = rule
            && equal.as_char() == '='
            && arrow.as_char() == '>'
        {
            inspect_tokens(body.stream(), findings);
        }
    }
}

fn inspect_attributes(attributes: &[(Span, Group)], findings: &mut Vec<Finding>) {
    let mut gates = Vec::new();
    let mut harness = None;
    for (hash, group) in attributes {
        let Ok(meta) = syn::parse2::<Meta>(group.stream()) else {
            continue;
        };
        let names: Vec<_> = meta
            .path()
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        if names == ["cfg"] && expressible_gate(&meta) {
            gates.push((*hash, group.clone()));
        } else if names == ["kithara", "test"] {
            harness = Some(group.clone());
        }
    }
    if let Some((hash, _)) = gates.first()
        && let Some(harness) = harness
    {
        findings.push(Finding {
            line: hash.start().line,
            gates,
            harness,
        });
    }
}

/// The parser owns predicate syntax and aliases. Only move a predicate when
/// that parser preserves its meaning. Raw flags with alias names stay raw.
fn expressible_gate(meta: &Meta) -> bool {
    let Meta::List(list) = meta else {
        return false;
    };
    let predicate = &list.tokens;
    let Ok(args) = syn::parse2::<TestArgs>(quote!(cfg(#predicate))) else {
        return false;
    };
    args.cfg()
        .is_some_and(|expanded| normalized(predicate.clone()) == normalized(expanded.clone()))
}

/// Ignore optional trailing commas when comparing predicate token trees.
fn normalized(tokens: TokenStream) -> String {
    let mut tokens: Vec<_> = tokens.into_iter().collect();
    if matches!(tokens.last(), Some(TokenTree::Punct(comma)) if comma.as_char() == ',') {
        tokens.pop();
    }
    tokens
        .into_iter()
        .map(|token| match token {
            TokenTree::Group(group) => {
                format!("{:?}({})", group.delimiter(), normalized(group.stream()))
            }
            token => token.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn arguments(attribute: &Group) -> Option<Group> {
    attribute
        .stream()
        .into_iter()
        .find_map(|token| match token {
            TokenTree::Group(group) => Some(group),
            _ => None,
        })
}

fn inner(source: &str, group: &Group) -> String {
    source
        .get(group.span_open().byte_range().end..group.span_close().byte_range().start)
        .expect("group spans lie within the parsed source")
        .to_owned()
}

fn append(group: &Group, option: &str) -> (Range<usize>, String) {
    let end = group.span_close().byte_range().start;
    let last = group.stream().into_iter().last();
    let separator = if last.is_none()
        || matches!(last, Some(TokenTree::Punct(comma)) if comma.as_char() == ',')
    {
        ""
    } else {
        ", "
    };
    (end..end, format!("{separator}{option}"))
}

/// Move gates to the entire test. A macro repetition can emit no options,
/// so only edit arguments that parse before expansion.
fn edits(source: &str, finding: &Finding) -> Vec<(Range<usize>, String)> {
    let harness = &finding.harness;
    let predicates: Vec<_> = finding
        .gates
        .iter()
        .filter_map(|(_, group)| arguments(group))
        .map(|g| inner(source, &g))
        .collect();
    let predicate = if let [predicate] = predicates.as_slice() {
        predicate.clone()
    } else {
        format!("all({})", predicates.join(", "))
    };
    let mut edits = Vec::new();
    if let Some(args) = arguments(harness) {
        if syn::parse2::<TestArgs>(args.stream()).is_err() {
            return edits;
        }
        let tokens: Vec<_> = args.stream().into_iter().collect();
        let existing = tokens.windows(2).find_map(|pair| match pair {
            [TokenTree::Ident(name), TokenTree::Group(group)] if name == "cfg" => Some(group),
            _ => None,
        });
        if let Some(existing) = existing {
            let range =
                existing.span_open().byte_range().end..existing.span_close().byte_range().start;
            edits.push((
                range,
                format!("all({}, {predicate})", inner(source, existing)),
            ));
        } else {
            edits.push(append(&args, &format!("cfg({predicate})")));
        }
    } else {
        let end = harness.span_close().byte_range().start;
        edits.push((end..end, format!("(cfg({predicate}))")));
    }
    for (hash, gate) in &finding.gates {
        let range = gate.span().byte_range();
        let end = source
            .get(range.end..)
            .expect("attribute spans lie within the parsed source")
            .find(|c: char| !c.is_whitespace())
            .map_or(range.end, |n| range.end + n);
        edits.push((hash.byte_range().start..end, String::new()));
    }
    edits
}

pub(super) fn rewrite(source: &str, findings: &[Finding]) -> String {
    let mut edits: Vec<_> = findings.iter().flat_map(|f| edits(source, f)).collect();
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut output = source.to_owned();
    for (range, replacement) in edits {
        output.replace_range(range, &replacement);
    }
    output
}
