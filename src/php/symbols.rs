use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::syntax::{contents, tree};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Kind {
    Class,
    Interface,
    Trait,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Symbol {
    pub name: String,
    pub kind: Kind,
    pub base: Option<String>,
    pub interfaces: Vec<String>,
    pub traits: Vec<TraitUse>,
    pub methods: Vec<Method>,
    pub conditional: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TraitUse {
    pub names: Vec<String>,
    pub adapted: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Method {
    pub name: String,
    pub line: usize,
    pub public: bool,
    pub abstract_method: bool,
}

pub(crate) struct Located {
    pub path: String,
    pub symbol: Symbol,
}

pub(crate) struct PhpParser(Parser);

impl PhpParser {
    pub(crate) fn new() -> Result<Self> {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_php::LANGUAGE_PHP.into())?;
        Ok(Self(parser))
    }

    pub(crate) fn parse(
        &mut self,
        bytes: &[u8],
        expired: &dyn Fn() -> bool,
    ) -> Option<Vec<Symbol>> {
        let source = std::str::from_utf8(bytes).ok()?;
        let root = tree(&mut self.0, source, expired)?;
        if root.root_node().has_error() {
            return None;
        }
        let mut symbols = Vec::new();
        if !region(root.root_node(), "", source, expired, &mut symbols) {
            return None;
        }
        Some(symbols)
    }
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = node.walk();
    let mut first = true;
    std::iter::from_fn(move || {
        loop {
            let found = if std::mem::take(&mut first) {
                cursor.goto_first_child()
            } else {
                cursor.goto_next_sibling()
            };
            if !found {
                return None;
            }
            if cursor.node().is_named() {
                return Some(cursor.node());
            }
        }
    })
}

fn region<'a>(
    root: Node<'_>,
    mut namespace: &'a str,
    source: &'a str,
    expired: &dyn Fn() -> bool,
    output: &mut Vec<Symbol>,
) -> bool {
    let mut aliases = BTreeMap::new();
    for node in children(root) {
        if expired() || output.len() >= 4096 {
            return false;
        }
        match node.kind() {
            "namespace_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|name| contents(name, source))
                    .unwrap_or_default();
                if let Some(body) = node.child_by_field_name("body") {
                    if !region(body, name, source, expired, output) {
                        return false;
                    }
                } else {
                    namespace = name;
                    aliases.clear();
                }
            }
            "namespace_use_declaration" => imports(node, source, &mut aliases),
            "class_declaration" | "interface_declaration" | "trait_declaration" => {
                output.extend(symbol(node, namespace, &aliases, source, false));
            }
            "function_definition"
            | "if_statement"
            | "try_statement"
            | "switch_statement"
            | "for_statement"
            | "foreach_statement"
            | "while_statement"
            | "do_statement" => {
                // Class-like declarations in control flow are candidates only.
                for child in crate::syntax::nodes(node) {
                    if expired() || output.len() >= 4096 {
                        return false;
                    }
                    if matches!(
                        child.kind(),
                        "class_declaration" | "interface_declaration" | "trait_declaration"
                    ) {
                        output.extend(symbol(child, namespace, &aliases, source, true));
                    }
                }
            }
            _ => {}
        }
    }
    true
}

pub(crate) fn imports(node: Node<'_>, source: &str, aliases: &mut BTreeMap<String, String>) {
    visit_imports(node, source, |_, alias, name| {
        aliases.insert(alias.to_ascii_lowercase(), name);
    });
}

pub(crate) fn visit_imports<'a>(
    node: Node<'a>,
    source: &'a str,
    mut visit: impl FnMut(Node<'a>, &'a str, String),
) {
    if node.child_by_field_name("type").is_some() {
        return;
    }
    let body = node.child_by_field_name("body");
    let prefix = body
        .and_then(|_| children(node).find(|child| child.kind() == "namespace_name"))
        .map(|name| contents(name, source))
        .unwrap_or_default();
    for clause in children(body.unwrap_or(node)).filter(|n| n.kind() == "namespace_use_clause") {
        if clause.child_by_field_name("type").is_some() {
            continue;
        }
        let Some(name) = children(clause).find(|child| name_node(*child)) else {
            continue;
        };
        let text = contents(name, source).trim_start_matches('\\');
        let alias = clause
            .child_by_field_name("alias")
            .map(|name| contents(name, source))
            .unwrap_or_else(|| text.rsplit('\\').next().unwrap_or(text));
        visit(name, alias, qualify(prefix, text));
    }
}

fn name_node(node: Node<'_>) -> bool {
    matches!(node.kind(), "name" | "qualified_name" | "relative_name")
}

fn qualify(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}\\{name}")
    }
}

pub(crate) fn expand(name: &str, namespace: &str, aliases: &BTreeMap<String, String>) -> String {
    if let Some(absolute) = name.strip_prefix('\\') {
        return absolute.to_owned();
    }
    let (first, rest) = name.split_once('\\').unwrap_or((name, ""));
    if first.eq_ignore_ascii_case("namespace") && !rest.is_empty() {
        return qualify(namespace, rest);
    }
    if let Some(alias) = aliases.get(&first.to_ascii_lowercase()) {
        return qualify(alias, rest).trim_end_matches('\\').to_owned();
    }
    qualify(namespace, name)
}

pub(crate) fn inheritance(
    node: Node<'_>,
    namespace: &str,
    aliases: &BTreeMap<String, String>,
    source: &str,
) -> (Option<String>, Vec<String>) {
    let resolve = |node| expand(contents(node, source), namespace, aliases);
    let bases = children(node)
        .find(|child| child.kind() == "base_clause")
        .into_iter()
        .flat_map(children)
        .filter(|child| name_node(*child))
        .map(resolve);
    if node.kind() == "interface_declaration" {
        (None, bases.collect())
    } else {
        let interfaces = children(node)
            .find(|child| child.kind() == "class_interface_clause")
            .into_iter()
            .flat_map(children)
            .filter(|child| name_node(*child))
            .map(resolve)
            .collect();
        (bases.into_iter().next(), interfaces)
    }
}

fn symbol(
    node: Node<'_>,
    namespace: &str,
    aliases: &BTreeMap<String, String>,
    source: &str,
    conditional: bool,
) -> Option<Symbol> {
    let kind = match node.kind() {
        "class_declaration" => Kind::Class,
        "interface_declaration" => Kind::Interface,
        "trait_declaration" => Kind::Trait,
        _ => return None,
    };
    let name = qualify(
        namespace,
        contents(node.child_by_field_name("name")?, source),
    );
    let resolve = |node| expand(contents(node, source), namespace, aliases);
    let (base, interfaces) = inheritance(node, namespace, aliases, source);
    let body = node.child_by_field_name("body")?;
    let traits = children(body)
        .filter(|child| child.kind() == "use_declaration")
        .map(|usage| TraitUse {
            names: children(usage)
                .filter(|child| name_node(*child))
                .map(resolve)
                .collect(),
            adapted: children(usage)
                .any(|child| child.kind() == "use_list" && child.named_child_count() > 0),
        })
        .collect();
    let methods = children(body)
        .filter(|child| child.kind() == "method_declaration")
        .filter_map(|method| {
            let name = contents(method.child_by_field_name("name")?, source).to_owned();
            let public = children(method)
                .find(|child| child.kind() == "visibility_modifier")
                .is_none_or(|modifier| contents(modifier, source).eq_ignore_ascii_case("public"));
            Some(Method {
                name,
                line: method.start_position().row + 1,
                public,
                abstract_method: method.child_by_field_name("body").is_none(),
            })
        })
        .collect();
    Some(Symbol {
        name,
        kind,
        base,
        interfaces,
        traits,
        methods,
        conditional,
    })
}
