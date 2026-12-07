use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use tree_sitter::{Node, Parser};

use crate::{
    php::symbols::{expand, visit_imports},
    syntax::{contents, nodes, tree},
};

use super::rules::{Kind, Reference, core_type, identifier};

type Bindings = BTreeMap<String, Vec<String>>;

#[derive(Default)]
struct Names<'a> {
    namespace: &'a str,
    aliases: BTreeMap<String, String>,
}

struct Class {
    name: String,
    parent: Option<String>,
    interfaces: Vec<String>,
    properties: Bindings,
    members: BTreeSet<String>,
    has_traits: bool,
}

struct Environment<'a> {
    names: &'a Names<'a>,
    class: Option<&'a Class>,
}

pub(super) fn declarations(
    parser: &mut Parser,
    bytes: &[u8],
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<crate::php::symbols::Symbol>> {
    let source = std::str::from_utf8(bytes).ok()?;
    let document = tree(parser, source, cancelled)?;
    let root = document.root_node();
    if root.has_error() {
        let corrected = crate::compatibility::surface::normalize_readonly_promotion(root, source)?;
        let document = tree(parser, &corrected.source, cancelled)?;
        crate::php::symbols::declarations(document.root_node(), &corrected.source, cancelled)
    } else {
        crate::php::symbols::declarations(root, source, cancelled)
    }
}

pub(super) fn references(
    parser: &mut Parser,
    source: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Reference>> {
    let document = tree(parser, source, cancelled).context("PHP parsing was interrupted.")?;
    let root = document.root_node();
    let mut scan = Scanner {
        source,
        cancelled,
        references: BTreeSet::new(),
    };
    if !root.has_error() {
        scan.region(root, "", 0)?;
    } else {
        let corrected = crate::compatibility::surface::normalize_readonly_promotion(root, source)
            .context("PHP contains syntax errors.")?;
        let document =
            tree(parser, &corrected.source, cancelled).context("PHP parsing was interrupted.")?;
        ensure!(
            !document.root_node().has_error(),
            "PHP contains syntax errors."
        );
        let mut corrected_scan = Scanner {
            source: &corrected.source,
            cancelled,
            references: BTreeSet::new(),
        };
        corrected_scan.region(document.root_node(), "", 0)?;
        scan.references
            .extend(corrected_scan.references.into_iter().map(|mut reference| {
                reference.offset = corrected.original_offset(reference.offset);
                reference
            }));
    }
    Ok(scan.references.into_iter().collect())
}

struct Scanner<'a> {
    source: &'a str,
    cancelled: &'a dyn Fn() -> bool,
    references: BTreeSet<Reference>,
}

impl<'a> Scanner<'a> {
    fn region(&mut self, root: Node<'a>, namespace: &'a str, depth: usize) -> Result<()> {
        self.check(depth)?;
        let mut names = Names {
            namespace,
            ..Default::default()
        };
        let mut variables = Bindings::new();
        for node in children(root) {
            self.check(depth)?;
            match node.kind() {
                "namespace_definition" => {
                    let namespace = node
                        .child_by_field_name("name")
                        .map(|name| self.text(name))
                        .unwrap_or_default();
                    if let Some(body) = node.child_by_field_name("body") {
                        self.region(body, namespace, depth + 1)?;
                    } else {
                        names = Names {
                            namespace,
                            ..Default::default()
                        };
                        variables.clear();
                    }
                }
                "namespace_use_declaration" => {
                    visit_imports(node, self.source, |location, alias, name| {
                        self.add(location, &name, Kind::Import);
                        names.aliases.insert(alias.to_ascii_lowercase(), name);
                    })
                }
                _ => self.visit(
                    node,
                    &Environment {
                        names: &names,
                        class: None,
                    },
                    &mut variables,
                    depth + 1,
                )?,
            }
        }
        Ok(())
    }

    fn check(&self, depth: usize) -> Result<()> {
        ensure!(!(self.cancelled)(), "Analysis cancelled.");
        ensure!(
            depth <= 256,
            "PHP syntax exceeds the analysis nesting limit."
        );
        ensure!(
            self.references.len() <= 150_000,
            "PHP file exceeds the reference limit."
        );
        Ok(())
    }

    fn visit(
        &mut self,
        node: Node<'a>,
        env: &Environment<'_>,
        variables: &mut Bindings,
        depth: usize,
    ) -> Result<()> {
        self.check(depth)?;
        match node.kind() {
            "class_declaration"
            | "trait_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "anonymous_class" => {
                return self.class(node, env, depth);
            }
            "method_declaration"
            | "function_definition"
            | "anonymous_function"
            | "arrow_function" => {
                return self.function(node, env, variables, depth);
            }
            "if_statement"
            | "switch_statement"
            | "try_statement"
            | "for_statement"
            | "foreach_statement"
            | "while_statement"
            | "do_statement"
            | "conditional_expression"
            | "match_expression" => {
                // Invalidate bindings written on any branch before following its siblings.
                let mut invalidated = BTreeSet::new();
                for child in nodes(node) {
                    self.check(depth)?;
                    invalidated.extend(
                        written_variables(child)
                            .into_iter()
                            .map(|name| self.text(name)),
                    );
                }
                for name in invalidated {
                    variables.remove(name);
                }
                for child in children(node) {
                    let mut branch = variables.clone();
                    self.visit(child, env, &mut branch, depth + 1)?;
                }
                return Ok(());
            }
            "assignment_expression" | "augmented_assignment_expression" => {
                for child in children(node) {
                    self.visit(child, env, variables, depth + 1)?;
                }
                if let Some(name) = assignment_name(node) {
                    let value = if node.kind() == "assignment_expression" {
                        node.child_by_field_name("right")
                            .map(|value| self.owners(value, env, variables))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    variables.insert(self.text(name).into(), value);
                }
                return Ok(());
            }
            "comment" => {
                for (name, types) in self.doc_bindings(node, "@var", env) {
                    variables.insert(name, types);
                }
            }
            "named_type" | "type_list" | "use_declaration" | "attribute" => {
                for name in children(node).filter(|child| name_node(*child)) {
                    if let Some(symbol) = self.resolve(name, env) {
                        self.add(name, &symbol, Kind::Type);
                    }
                }
            }
            "object_creation_expression" | "instanceof_expression" | "binary_expression" => {
                let name = match node.kind() {
                    "object_creation_expression" => node.named_child(0),
                    "binary_expression"
                        if node
                            .child_by_field_name("operator")
                            .is_some_and(|op| op.kind() == "instanceof") =>
                    {
                        node.child_by_field_name("right")
                    }
                    _ => None,
                };
                if let Some(name) = name
                    && let Some(symbol) = self.resolve(name, env)
                {
                    self.add(name, &symbol, Kind::Type);
                }
            }
            "scoped_call_expression"
            | "scoped_property_access_expression"
            | "member_call_expression"
            | "nullsafe_member_call_expression"
            | "member_access_expression"
            | "nullsafe_member_access_expression"
            | "class_constant_access_expression" => self.member(node, env, variables),
            "catch_clause" => {
                if let (Some(name), Some(ty)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("type"),
                ) {
                    variables.insert(self.text(name).into(), self.types(ty, env));
                }
            }
            _ => {}
        }
        for child in children(node) {
            self.visit(child, env, variables, depth + 1)?;
        }
        Ok(())
    }

    fn function(
        &mut self,
        node: Node<'a>,
        env: &Environment<'_>,
        inherited: &Bindings,
        depth: usize,
    ) -> Result<()> {
        let mut variables = Bindings::new();
        if node.kind() == "arrow_function" {
            variables.clone_from(inherited);
        } else if let Some(usage) =
            children(node).find(|child| child.kind() == "anonymous_function_use_clause")
        {
            for name in children(usage).filter(|child| child.kind() == "variable_name") {
                if let Some(types) = inherited.get(self.text(name)) {
                    variables.insert(self.text(name).into(), types.clone());
                }
            }
        }
        if let Some(doc) = doc(node, self.source) {
            variables.extend(self.doc_bindings(doc, "@param", env));
        }
        if let Some(parameters) = node.child_by_field_name("parameters") {
            for param in children(parameters) {
                if let Some(name) = node_name(param) {
                    let binding = variables.entry(self.text(name).into()).or_default();
                    if let Some(ty) = param.child_by_field_name("type") {
                        *binding = self.types(ty, env);
                    }
                }
            }
        }
        let env = Environment {
            names: env.names,
            class: env.class.filter(|_| node.kind() != "function_definition"),
        };
        for child in children(node) {
            self.visit(child, &env, &mut variables, depth + 1)?;
        }
        Ok(())
    }

    fn class(&mut self, node: Node<'a>, env: &Environment<'_>, depth: usize) -> Result<()> {
        let name = node
            .child_by_field_name("name")
            .map(|name| expand(self.text(name), env.names.namespace, &BTreeMap::new()))
            .unwrap_or_default();
        let interface = node.kind() == "interface_declaration";
        let mut class = Class {
            name,
            parent: None,
            interfaces: Vec::new(),
            properties: Bindings::new(),
            members: BTreeSet::new(),
            has_traits: false,
        };
        for clause in children(node) {
            let rule = match clause.kind() {
                "base_clause" if interface => Kind::Inherit,
                "base_clause" => Kind::Extend,
                "class_interface_clause" => Kind::Implement,
                _ => continue,
            };
            for name in children(clause) {
                if let Some(parent) = self.resolve(name, env) {
                    self.add(name, &parent, rule);
                    if rule == Kind::Extend {
                        class.parent = Some(parent);
                    } else {
                        class.interfaces.push(parent);
                    }
                }
            }
        }
        if let Some(body) = node.child_by_field_name("body") {
            for member in children(body) {
                match member.kind() {
                    "use_declaration" => class.has_traits = true,
                    "property_declaration" => {
                        let env = Environment {
                            names: env.names,
                            class: Some(&class),
                        };
                        let types = member
                            .child_by_field_name("type")
                            .map(|ty| self.types(ty, &env))
                            .unwrap_or_else(|| {
                                doc(member, self.source)
                                    .and_then(|comment| {
                                        self.doc_types(comment, "@var", &env).into_iter().next()
                                    })
                                    .map(|(types, _)| types)
                                    .unwrap_or_default()
                            });
                        for name in children(member)
                            .filter(|child| child.kind() == "property_element")
                            .filter_map(node_name)
                        {
                            self.override_member(&class, name, Kind::OverrideProperty);
                            class
                                .properties
                                .insert(self.text(name).into(), types.clone());
                            class.members.insert(self.text(name).into());
                        }
                    }
                    "const_declaration" => {
                        for name in children(member)
                            .filter(|child| child.kind() == "const_element")
                            .filter_map(|constant| constant.named_child(0))
                        {
                            self.override_member(&class, name, Kind::OverrideConstant);
                            class.members.insert(self.text(name).into());
                        }
                    }
                    "method_declaration" => {
                        let Some(name) = node_name(member) else {
                            continue;
                        };
                        let name = self.text(name).to_ascii_lowercase();
                        if name == "__construct" {
                            let parameters = member
                                .child_by_field_name("parameters")
                                .into_iter()
                                .flat_map(children);
                            for parameter in parameters
                                .filter(|param| param.kind() == "property_promotion_parameter")
                            {
                                if let Some(name) = node_name(parameter) {
                                    let env = Environment {
                                        names: env.names,
                                        class: Some(&class),
                                    };
                                    let types = parameter
                                        .child_by_field_name("type")
                                        .map(|ty| self.types(ty, &env))
                                        .unwrap_or_default();
                                    self.override_member(&class, name, Kind::OverrideProperty);
                                    class.properties.insert(self.text(name).into(), types);
                                    class.members.insert(self.text(name).into());
                                }
                            }
                        } else {
                            class.members.insert(format!("{name}()"));
                        }
                    }
                    _ => {}
                }
            }
        }
        let env = Environment {
            names: env.names,
            class: Some(&class),
        };
        let mut bindings = Bindings::new();
        for child in children(node)
            .filter(|child| !matches!(child.kind(), "base_clause" | "class_interface_clause"))
        {
            self.visit(child, &env, &mut bindings, depth + 1)?;
        }
        Ok(())
    }

    fn override_member(&mut self, class: &Class, name: Node<'_>, kind: Kind) {
        for parent in class.parent.iter().chain(
            class
                .interfaces
                .iter()
                .filter(|_| kind == Kind::OverrideConstant),
        ) {
            self.add_member(name, parent, self.text(name), kind);
        }
    }

    fn member(&mut self, node: Node<'a>, env: &Environment<'_>, variables: &Bindings) {
        let (scope, name, kind) = match node.kind() {
            "class_constant_access_expression" => {
                (node.named_child(0), node.named_child(1), Kind::Constant)
            }
            "scoped_call_expression" => (
                node.child_by_field_name("scope"),
                node_name(node),
                Kind::Method,
            ),
            "scoped_property_access_expression" => (
                node.child_by_field_name("scope"),
                node_name(node),
                Kind::Property,
            ),
            "member_call_expression" | "nullsafe_member_call_expression" => (
                node.child_by_field_name("object"),
                node_name(node),
                Kind::Method,
            ),
            _ => (
                node.child_by_field_name("object"),
                node_name(node),
                Kind::Property,
            ),
        };
        let (Some(scope), Some(name)) = (scope, name) else {
            return;
        };
        let text = self.text(name);
        let scoped_property = node.kind() == "scoped_property_access_expression";
        if !(name.kind() == "name" && identifier(text)
            || scoped_property
                && name.kind() == "variable_name"
                && text.strip_prefix('$').is_some_and(identifier))
        {
            return;
        }
        if let Some(symbol) = self.resolve(scope, env) {
            self.add(scope, &symbol, Kind::Type);
        }
        if kind == Kind::Constant && text.eq_ignore_ascii_case("class") {
            return;
        }
        let key = match kind {
            Kind::Method => format!("{text}()"),
            Kind::Property if !scoped_property => format!("${text}"),
            _ => text.into(),
        };
        for owner in self.owners(scope, env, variables) {
            if owner.is_empty() {
                if let Some(class) = env.class {
                    let member = if kind == Kind::Method {
                        key.to_ascii_lowercase()
                    } else {
                        key.clone()
                    };
                    if !class.has_traits && !class.members.contains(&member) {
                        for parent in class.parent.iter().chain(&class.interfaces) {
                            self.add_member(name, parent, &key, kind);
                        }
                    }
                }
            } else {
                self.add_member(name, &owner, &key, kind);
            }
        }
    }

    fn owners(&self, node: Node<'a>, env: &Environment<'_>, variables: &Bindings) -> Vec<String> {
        match node.kind() {
            "variable_name" if self.text(node) == "$this" => env
                .class
                .map(|class| vec![class.name.clone()])
                .unwrap_or_default(),
            "variable_name" => variables.get(self.text(node)).cloned().unwrap_or_default(),
            "object_creation_expression" => node
                .named_child(0)
                .and_then(|name| self.resolve(name, env))
                .into_iter()
                .collect(),
            "parenthesized_expression" => node
                .named_child(0)
                .map(|child| self.owners(child, env, variables))
                .unwrap_or_default(),
            "member_access_expression" | "nullsafe_member_access_expression"
                if node
                    .child_by_field_name("object")
                    .is_some_and(|object| self.text(object) == "$this") =>
            {
                env.class
                    .and_then(|class| {
                        node_name(node)
                            .and_then(|name| class.properties.get(&format!("${}", self.text(name))))
                    })
                    .cloned()
                    .unwrap_or_default()
            }
            _ => self.resolve(node, env).into_iter().collect(),
        }
    }

    fn resolve(&self, node: Node<'a>, env: &Environment<'_>) -> Option<String> {
        if !(name_node(node) || node.kind() == "relative_scope") {
            return None;
        }
        resolve_type(self.text(node), env)
    }

    fn types(&self, ty: Node<'a>, env: &Environment<'_>) -> Vec<String> {
        nodes(ty)
            .filter(|node| {
                name_node(*node)
                    && node
                        .parent()
                        .is_some_and(|parent| matches!(parent.kind(), "named_type" | "type_list"))
            })
            .filter_map(|node| self.resolve(node, env))
            .collect()
    }

    fn doc_types(
        &self,
        comment: Node<'a>,
        tag: &str,
        env: &Environment<'_>,
    ) -> Vec<(Vec<String>, &'a str)> {
        self.text(comment)
            .lines()
            .filter_map(|line| {
                let content = line
                    .trim_start_matches(|ch: char| ch.is_whitespace() || ch == '/' || ch == '*')
                    .strip_prefix(tag)?;
                if !content.starts_with(char::is_whitespace) {
                    return None;
                }
                let mut fields = content.split_whitespace();
                let types = doc_type_names(fields.next()?)
                    .filter_map(|name| resolve_type(name, env))
                    .collect();
                Some((types, fields.next().unwrap_or_default()))
            })
            .collect()
    }

    fn doc_bindings(&self, comment: Node<'a>, tag: &str, env: &Environment<'_>) -> Bindings {
        self.doc_types(comment, tag, env)
            .into_iter()
            .filter(|(_, name)| name.strip_prefix('$').is_some_and(identifier))
            .map(|(types, name)| (name.into(), types))
            .collect()
    }

    fn text(&self, node: Node<'_>) -> &'a str {
        contents(node, self.source)
    }

    fn add(&mut self, location: Node<'_>, symbol: &str, kind: Kind) {
        if core_type(symbol) {
            self.references.insert(Reference {
                offset: location.start_byte(),
                symbol: format!("\\{}", symbol.trim_start_matches('\\')),
                kind,
            });
        }
    }

    fn add_member(&mut self, location: Node<'_>, owner: &str, member: &str, kind: Kind) {
        if !owner.is_empty() && owner.len() <= 1024 {
            self.references.insert(Reference {
                offset: location.start_byte(),
                symbol: format!("\\{}::{member}", owner.trim_start_matches('\\')),
                kind,
            });
        }
    }
}

fn doc_type_names(mut declaration: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        loop {
            declaration = declaration.trim_start_matches(['?', '(', ')', '|', '&']);
            if declaration.is_empty() {
                return None;
            }
            let mut depth = 0_i32;
            let end = declaration
                .char_indices()
                .find_map(|(index, ch)| match ch {
                    '<' => {
                        depth += 1;
                        None
                    }
                    '>' => {
                        depth -= 1;
                        None
                    }
                    '|' | '&' | ')' if depth == 0 => Some(index),
                    _ => None,
                })
                .unwrap_or(declaration.len());
            let (ty, rest) = declaration.split_at(end);
            declaration = rest;
            if let Some(name) = ty.split('<').next().filter(|name| !name.is_empty()) {
                return Some(name);
            }
        }
    })
}

fn resolve_type(name: &str, env: &Environment<'_>) -> Option<String> {
    match name.to_ascii_lowercase().as_str() {
        "self" | "static" => env.class.map(|class| class.name.clone()),
        "parent" => env.class.and_then(|class| class.parent.clone()),
        _ if name.trim_start_matches('\\').split('\\').all(identifier) => {
            Some(expand(name, env.names.namespace, &env.names.aliases))
        }
        _ => None,
    }
}

fn doc<'a>(node: Node<'a>, source: &str) -> Option<Node<'a>> {
    node.prev_named_sibling().filter(|previous| {
        previous.kind() == "comment" && contents(*previous, source).starts_with("/**")
    })
}

fn written_variables(node: Node<'_>) -> Vec<Node<'_>> {
    let target = match node.kind() {
        "foreach_statement" => node
            .children(&mut node.walk())
            .skip_while(|child| child.kind() != "as")
            .skip(1)
            .find(|child| child.is_named() && child.kind() != "comment"),
        "assignment_expression" | "augmented_assignment_expression" => {
            node.child_by_field_name("left")
        }
        _ => None,
    };
    let mut pending = target.into_iter().collect::<Vec<_>>();
    let mut variables = Vec::new();
    while let Some(node) = pending.pop() {
        match node.kind() {
            "variable_name" => variables.push(node),
            "pair" | "list_literal" | "by_ref" => pending.extend(children(node)),
            _ => {}
        }
    }
    variables
}

fn assignment_name(node: Node<'_>) -> Option<Node<'_>> {
    matches!(
        node.kind(),
        "assignment_expression" | "augmented_assignment_expression"
    )
    .then(|| node.child_by_field_name("left"))
    .flatten()
    .filter(|node| node.kind() == "variable_name")
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    node.named_children(&mut node.walk())
        .collect::<Vec<_>>()
        .into_iter()
}

fn name_node(node: Node<'_>) -> bool {
    matches!(node.kind(), "name" | "qualified_name" | "relative_name")
}

fn node_name(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("name")
}
