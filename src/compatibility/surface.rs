use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::{
    php::symbols::{TraitUse, imports, inheritance, trait_uses},
    syntax::{contents, nodes, tree},
};

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Surface {
    pub existence: BTreeSet<String>,
    pub api: BTreeSet<String>,
    pub deprecation: BTreeSet<String>,
    #[serde(default)]
    pub types: BTreeMap<String, Type>,
    #[serde(skip)]
    inherited_docs: InheritedDocs,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Type {
    pub interface: bool,
    pub parent: Option<String>,
    pub interfaces: Vec<String>,
    pub traits: Vec<TraitUse>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub abstract_methods: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub documented_methods: BTreeSet<String>,
}

#[derive(Default)]
struct InheritedDocs {
    parents: BTreeMap<String, Vec<String>>,
    methods: BTreeMap<String, BTreeMap<String, MethodDoc>>,
}

enum MethodDoc {
    Deprecated,
    Documented,
    Inherit(String),
}

pub(super) fn parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_php::LANGUAGE_PHP.into())?;
    Ok(parser)
}

pub(super) fn extend(
    output: &mut Surface,
    parser: &mut Parser,
    bytes: &[u8],
    expired: &dyn Fn() -> bool,
) -> Result<()> {
    let source = std::str::from_utf8(bytes)?;
    let document = tree(parser, source, expired).context("PHP release parsing was interrupted")?;
    let root = document.root_node();
    if !root.has_error() {
        return scope(output, root, "", source, expired);
    }
    let corrected = normalize_readonly_promotion(root, source)
        .context("Release PHP contains syntax errors.")?;
    let document =
        tree(parser, &corrected.source, expired).context("PHP release parsing was interrupted")?;
    let root = document.root_node();
    anyhow::ensure!(!root.has_error(), "Release PHP contains syntax errors.");
    scope(output, root, "", &corrected.source, expired)
}

pub(super) struct NormalizedPhp {
    pub source: String,
    insertions: BTreeSet<usize>,
}

impl NormalizedPhp {
    pub(super) fn original_offset(&self, corrected_offset: usize) -> usize {
        const INSERTION_LENGTH: usize = "public ".len();
        let inserted = self
            .insertions
            .iter()
            .enumerate()
            .take_while(|(index, offset)| {
                **offset + (index + 1) * INSERTION_LENGTH <= corrected_offset
            })
            .count();
        corrected_offset - inserted * INSERTION_LENGTH
    }
}

pub(super) fn normalize_readonly_promotion(root: Node<'_>, source: &str) -> Option<NormalizedPhp> {
    // The grammar requires explicit visibility for PHP's implicit public readonly promotions.
    let mut offsets = BTreeSet::new();
    for constructor in
        nodes(root).filter(|node| node.has_error() && node.kind() == "method_declaration")
    {
        if !constructor
            .child_by_field_name("name")
            .is_some_and(|node| contents(node, source).eq_ignore_ascii_case("__construct"))
        {
            continue;
        }
        let Some(parameters) = constructor.child_by_field_name("parameters") else {
            continue;
        };
        for node in parameters.named_children(&mut parameters.walk()) {
            let modifier = match node.kind() {
                "simple_parameter" if node.has_error() => node.child_by_field_name("type"),
                "ERROR"
                    if node.next_named_sibling().is_some_and(|next| {
                        next.kind() == "simple_parameter"
                            && source[node.end_byte()..next.start_byte()]
                                .chars()
                                .all(char::is_whitespace)
                    }) =>
                {
                    Some(node)
                }
                _ => None,
            };
            if let Some(modifier) = modifier
                && contents(modifier, source).eq_ignore_ascii_case("readonly")
            {
                offsets.insert(modifier.start_byte());
            }
        }
    }
    if offsets.is_empty() {
        return None;
    }
    let mut corrected = String::new();
    let mut previous = 0;
    for &offset in &offsets {
        corrected.push_str(&source[previous..offset]);
        corrected.push_str("public ");
        previous = offset;
    }
    corrected.push_str(&source[previous..]);
    Some(NormalizedPhp {
        source: corrected,
        insertions: offsets,
    })
}

fn scope<'a>(
    output: &mut Surface,
    root: Node<'_>,
    mut namespace: &'a str,
    source: &'a str,
    expired: &dyn Fn() -> bool,
) -> Result<()> {
    let mut aliases = BTreeMap::new();
    for node in root.named_children(&mut root.walk()) {
        anyhow::ensure!(!expired(), "Release preparation was interrupted.");
        match node.kind() {
            "namespace_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|name| contents(name, source))
                    .unwrap_or_default();
                if let Some(body) = node.child_by_field_name("body") {
                    scope(output, body, name, source, expired)?;
                } else {
                    namespace = name;
                    aliases.clear();
                }
            }
            "namespace_use_declaration" => imports(node, source, &mut aliases),
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration"
                if namespace == "Magento" || namespace.starts_with("Magento\\") =>
            {
                declaration(output, node, namespace, &aliases, source);
            }
            _ => {}
        }
    }
    Ok(())
}

fn declaration(
    output: &mut Surface,
    node: Node<'_>,
    namespace: &str,
    aliases: &BTreeMap<String, String>,
    source: &str,
) {
    let (Some(name), Some(body)) = (
        node.child_by_field_name("name"),
        node.child_by_field_name("body"),
    ) else {
        return;
    };
    let class = format!("\\{namespace}\\{}", contents(name, source));
    let class_key = symbol_key(&class);
    let (parent, interfaces) = inheritance(node, namespace, aliases, source);
    let qualified = |name| format!("\\{name}");
    let parent = parent.map(qualified);
    let interfaces: Vec<_> = interfaces.into_iter().map(qualified).collect();
    if parent.is_some() || !interfaces.is_empty() {
        output.inherited_docs.parents.insert(
            class_key.clone(),
            parent
                .iter()
                .chain(&interfaces)
                .map(|name| symbol_key(name))
                .collect(),
        );
    }
    let traits = trait_uses(body, namespace, aliases, source);
    let abstract_methods = body
        .named_children(&mut body.walk())
        .filter(|node| {
            node.kind() == "method_declaration" && node.child_by_field_name("body").is_none()
        })
        .filter_map(|node| node.child_by_field_name("name"))
        .map(|name| format!("{}()", contents(name, source).to_ascii_lowercase()))
        .collect();
    output.types.insert(
        class.clone(),
        Type {
            interface: node.kind() == "interface_declaration",
            parent,
            interfaces,
            traits,
            abstract_methods,
            documented_methods: doc_comment(node, source)
                .into_iter()
                .flat_map(str::lines)
                .filter_map(|line| {
                    let tag = line
                        .trim_start_matches(|ch: char| ch.is_whitespace() || ch == '/' || ch == '*')
                        .strip_prefix("@method")?;
                    if !tag.starts_with(char::is_whitespace) {
                        return None;
                    }
                    let name = tag.split_once('(')?.0.split_whitespace().last()?;
                    Some(name.to_ascii_lowercase())
                })
                .collect(),
        },
    );
    let api = tag(node, source, "@api");
    output.add(class.clone(), api, tag(node, source, "@deprecated"));
    for member in body.named_children(&mut body.walk()) {
        let private = member.named_children(&mut member.walk()).any(|node| {
            node.kind() == "visibility_modifier"
                && contents(node, source).eq_ignore_ascii_case("private")
        });
        if private {
            continue;
        }
        let api = api || tag(member, source, "@api");
        let deprecated = tag(member, source, "@deprecated");
        match member.kind() {
            "method_declaration" => {
                if let Some(name) = member.child_by_field_name("name") {
                    let name = contents(name, source);
                    if name.eq_ignore_ascii_case("__construct") {
                        if let Some(parameters) = member.child_by_field_name("parameters") {
                            for parameter in parameters.named_children(&mut parameters.walk()) {
                                if parameter.kind() == "property_promotion_parameter"
                                    && !parameter.child_by_field_name("visibility").is_some_and(
                                        |visibility| {
                                            contents(visibility, source)
                                                .eq_ignore_ascii_case("private")
                                        },
                                    )
                                    && let Some(name) = parameter.child_by_field_name("name")
                                {
                                    output.add(
                                        format!("{class}::{}", contents(name, source)),
                                        api,
                                        deprecated,
                                    );
                                }
                            }
                        }
                    } else {
                        let symbol = format!("{class}::{name}()");
                        if let Some(comment) = doc_comment(member, source) {
                            let method_doc = if deprecated {
                                MethodDoc::Deprecated
                            } else if comment
                                .split(doc_separator)
                                .any(|word| word.eq_ignore_ascii_case("@inheritdoc"))
                            {
                                MethodDoc::Inherit(symbol.clone())
                            } else {
                                MethodDoc::Documented
                            };
                            output
                                .inherited_docs
                                .methods
                                .entry(class_key.clone())
                                .or_default()
                                .insert(name.to_ascii_lowercase(), method_doc);
                        }
                        output.add(symbol, api, deprecated);
                    }
                }
            }
            "property_declaration" | "const_declaration" => {
                for element in member.named_children(&mut member.walk()) {
                    let name = match element.kind() {
                        "property_element" => element.child_by_field_name("name"),
                        "const_element" => element
                            .named_child(0)
                            .filter(|child| child.kind() == "name"),
                        _ => None,
                    };
                    if let Some(name) = name {
                        output.add(
                            format!("{class}::{}", contents(name, source)),
                            api,
                            deprecated,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

impl Surface {
    fn add(&mut self, symbol: String, api: bool, deprecated: bool) {
        if api {
            self.api.insert(symbol.clone());
        }
        if deprecated {
            self.deprecation.insert(symbol.clone());
        }
        self.existence.insert(symbol);
    }

    pub(super) fn resolve_deprecations(&mut self, cancelled: &dyn Fn() -> bool) -> Result<()> {
        let docs = std::mem::take(&mut self.inherited_docs);
        for (class, methods) in &docs.methods {
            for (method, doc) in methods {
                anyhow::ensure!(!cancelled(), "Release preparation was cancelled.");
                if let MethodDoc::Inherit(symbol) = doc
                    && docs.deprecated_parent(class, method, cancelled)?
                {
                    self.deprecation.insert(symbol.clone());
                }
            }
        }
        Ok(())
    }
}

impl InheritedDocs {
    fn deprecated_parent(
        &self,
        class: &str,
        method: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let mut pending = VecDeque::from([class]);
        let mut seen = BTreeSet::from([class]);
        while let Some(current) = pending.pop_front() {
            anyhow::ensure!(!cancelled(), "Release preparation was cancelled.");
            if current != class {
                match self
                    .methods
                    .get(current)
                    .and_then(|methods| methods.get(method))
                {
                    Some(MethodDoc::Deprecated) => return Ok(true),
                    Some(MethodDoc::Documented) => return Ok(false),
                    _ => {}
                }
            }
            // Nearest declarations win. Undocumented or inherited docs continue through the archive.
            for parent in self
                .parents
                .get(current)
                .into_iter()
                .flatten()
                .map(String::as_str)
            {
                if seen.insert(parent) {
                    pending.push_back(parent);
                }
            }
        }
        Ok(false)
    }
}

fn symbol_key(name: &str) -> String {
    name.trim_start_matches('\\').to_ascii_lowercase()
}

fn tag(node: Node<'_>, source: &str, annotation: &str) -> bool {
    doc_comment(node, source)
        .is_some_and(|doc| doc.split(doc_separator).any(|word| word == annotation))
}

fn doc_comment<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    node.prev_named_sibling()
        .filter(|previous| previous.kind() == "comment")
        .and_then(|previous| contents(previous, source).strip_prefix("/**"))
}

fn doc_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '*' | '{' | '}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructor_promoted_properties_are_part_of_the_release_surface() {
        let source = r#"<?php
namespace Magento\Fixture;
/** @api */
class Example {
    public function __construct(readonly ExternalType $implicit, readonly int $other, public int $explicit, private int $hidden) {}
}"#;
        let mut php = parser().unwrap();
        let mut output = Surface::default();
        extend(&mut output, &mut php, source.as_bytes(), &|| false).unwrap();
        assert!(output.api.contains(r"\Magento\Fixture\Example::$implicit"));
        assert!(output.api.contains(r"\Magento\Fixture\Example::$explicit"));
        assert!(output.api.contains(r"\Magento\Fixture\Example::$other"));
        assert!(
            !output
                .existence
                .contains(r"\Magento\Fixture\Example::$hidden")
        );
    }
}
