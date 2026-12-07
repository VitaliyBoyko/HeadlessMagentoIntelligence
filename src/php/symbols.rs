use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::syntax::{contents, tree};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Kind {
    Class,
    Interface,
    Trait,
    Enum,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Symbol {
    pub name: String,
    pub kind: Kind,
    pub base: Option<String>,
    pub interfaces: Vec<String>,
    pub traits: Vec<TraitUse>,
    pub methods: Vec<Method>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub fields: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub documented_methods: BTreeSet<String>,
    pub conditional: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TraitUse {
    pub names: Vec<String>,
    pub adapted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<TraitAlias>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusions: Vec<TraitExclusion>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TraitAlias {
    pub owner: Option<String>,
    pub method: String,
    pub alias: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TraitExclusion {
    pub owner: String,
    pub method: String,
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
        let mut symbols = declarations(root.root_node(), source, expired)?;
        // The plugin index models interceptor classes, interfaces, and traits.
        symbols.retain(|symbol| symbol.kind != Kind::Enum);
        Some(symbols)
    }
}

pub(crate) fn declarations(
    root: Node<'_>,
    source: &str,
    expired: &dyn Fn() -> bool,
) -> Option<Vec<Symbol>> {
    let mut symbols = Vec::new();
    if root.has_error() || !region(root, "", source, expired, &mut symbols) {
        return None;
    }
    Some(symbols)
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
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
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
                        "class_declaration"
                            | "interface_declaration"
                            | "trait_declaration"
                            | "enum_declaration"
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
        "enum_declaration" => Kind::Enum,
        _ => return None,
    };
    let name = qualify(
        namespace,
        contents(node.child_by_field_name("name")?, source),
    );
    let (base, interfaces) = inheritance(node, namespace, aliases, source);
    let body = node.child_by_field_name("body")?;
    let traits = trait_uses(body, namespace, aliases, source);
    let fields = children(body)
        .flat_map(field_names)
        .map(|name| contents(name, source).to_owned())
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
        fields,
        documented_methods: documented_methods(node, source),
        conditional,
    })
}

pub(crate) fn documented_methods(node: Node<'_>, source: &str) -> BTreeSet<String> {
    node.prev_named_sibling()
        .filter(|previous| previous.kind() == "comment")
        .map(|comment| contents(comment, source))
        .filter(|comment| comment.starts_with("/**"))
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
        .collect()
}

fn field_names(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let elements = if node.kind() == "method_declaration" {
        node.child_by_field_name("parameters")
            .into_iter()
            .flat_map(children)
            .collect()
    } else if node.kind() == "enum_case" {
        vec![node]
    } else {
        children(node).collect::<Vec<_>>()
    };
    elements
        .into_iter()
        .filter_map(|element| match element.kind() {
            "property_promotion_parameter" | "property_element" => {
                element.child_by_field_name("name").and_then(|name| {
                    if name.kind() == "by_ref" {
                        name.named_child(0)
                    } else {
                        Some(name)
                    }
                })
            }
            "enum_case" => element.child_by_field_name("name"),
            "const_element" => element
                .named_child(0)
                .filter(|child| child.kind() == "name"),
            _ => None,
        })
}

pub(crate) fn trait_uses(
    body: Node<'_>,
    namespace: &str,
    aliases: &BTreeMap<String, String>,
    source: &str,
) -> Vec<TraitUse> {
    let resolve = |node| expand(contents(node, source), namespace, aliases);
    children(body)
        .filter(|child| child.kind() == "use_declaration")
        .map(|usage| {
            let mut traits = TraitUse {
                names: children(usage)
                    .filter(|child| name_node(*child))
                    .map(resolve)
                    .collect(),
                adapted: false,
                aliases: Vec::new(),
                exclusions: Vec::new(),
            };
            for clause in children(usage)
                .filter(|child| child.kind() == "use_list")
                .flat_map(children)
            {
                let mut parts = children(clause).filter(|child| child.kind() != "comment");
                let Some(name) = parts.next() else {
                    continue;
                };
                let (owner, method) = if name.kind() == "class_constant_access_expression" {
                    let Some((owner, method)) = name.named_child(0).zip(name.named_child(1)) else {
                        continue;
                    };
                    (Some(resolve(owner)), contents(method, source))
                } else {
                    (None, contents(name, source))
                };
                let method = format!("{}()", method.to_ascii_lowercase());
                match clause.kind() {
                    "use_as_clause" => {
                        traits.adapted = true;
                        if let Some(alias) = parts.find(|part| part.kind() == "name") {
                            traits.aliases.push(TraitAlias {
                                owner,
                                method,
                                alias: format!(
                                    "{}()",
                                    contents(alias, source).to_ascii_lowercase()
                                ),
                            });
                        }
                    }
                    "use_instead_of_clause" => {
                        traits.adapted = true;
                        if let Some(excluded) = parts.next() {
                            traits.exclusions.push(TraitExclusion {
                                owner: resolve(excluded),
                                method,
                            });
                        }
                    }
                    _ => {}
                }
            }
            traits
        })
        .collect()
}
