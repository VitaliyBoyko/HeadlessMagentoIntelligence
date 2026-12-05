use std::fmt::Write;

pub(crate) const NAME: &str = "ui_template";
pub(crate) const LIMIT: usize = 20;
pub(crate) const SCHEMA: &str = r#"queryType: ui_template
Resolves a literal UI template alias to candidate HTML files in module, theme, and library web roots.
Required: templatePath. Use a forward-slash alias such as Vendor_Module/widget, optionally prefixed with text! or ending in .html. Maximum length is 4096 characters.
The text reply includes normalizedPath, sorted project-relative paths, candidate counts, and truncation at 20 files.
Example parametersJson:
{"templatePath":"Magento_Ui/form/element/input"}"#;

const INVALID: &str = "Invalid templatePath: provide a non-empty literal forward-slash UI template path inside the project; absolute paths, URLs and parent traversal are unsupported.";

pub(crate) struct Request<'a> {
    pub raw: &'a str,
    pub normalized: String,
}

impl<'a> Request<'a> {
    pub(crate) fn parse(raw: &'a str) -> Result<Self, &'static str> {
        let raw = raw.trim();
        if raw.encode_utf16().count() > 4096 {
            return Err("Invalid templatePath: maximum length is 4096 characters.");
        }
        let unquoted = raw.replace(['"', '\''], "");
        let path = unquoted.trim();
        let path = path.strip_prefix("text!").unwrap_or(path);
        let path = path.strip_suffix(".html").unwrap_or(path);
        if path.trim().is_empty()
            || path.starts_with('/')
            || path.ends_with('/')
            || path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| matches!(part, "." | ".."))
            || module_name(path)
        {
            return Err(INVALID);
        }
        Ok(Self {
            raw,
            normalized: path.into(),
        })
    }

    pub(crate) fn qualified(&self) -> Option<(&str, &str)> {
        self.normalized
            .split_once('/')
            .filter(|(module, _)| module_name(module))
    }
}

fn module_name(name: &str) -> bool {
    let Some((vendor, module)) = name.split_once('_') else {
        return false;
    };
    let component = |name: &str| {
        name.len() >= 2
            && name.as_bytes()[0].is_ascii_uppercase()
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
    };
    component(vendor) && component(module)
}

pub(crate) fn html_path(alias: &str) -> String {
    if alias.ends_with(".html") {
        alias.into()
    } else {
        format!("{alias}.html")
    }
}

pub(crate) fn fallback_roots(module: &str) -> (String, String) {
    let (vendor, name) = module
        .split_once('_')
        .expect("qualified module has a vendor");
    let bytes = name.as_bytes();
    let mut package = String::new();
    for (index, &byte) in bytes.iter().enumerate() {
        let previous = index.checked_sub(1).map(|previous| bytes[previous]);
        if byte.is_ascii_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_ascii_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_ascii_uppercase()
                        && bytes.get(index + 1).is_some_and(u8::is_ascii_lowercase))
            })
        {
            package.push('-');
        }
        package.push(char::from(byte.to_ascii_lowercase()));
    }
    (
        format!("app/code/{vendor}/{name}"),
        format!("vendor/{}/module-{package}", vendor.to_ascii_lowercase()),
    )
}

pub(crate) struct Candidates {
    pub total: usize,
    pub paths: Vec<String>,
    pub incomplete: Vec<String>,
}

pub(crate) fn render(request: &Request<'_>, candidates: &Candidates) -> String {
    let head = if candidates.total == 0 && !candidates.incomplete.is_empty() {
        "UI template candidate coverage is incomplete".into()
    } else if candidates.total == 0 {
        format!("No UI template files matched \"{}\".", request.raw)
    } else {
        format!("UI template candidates for \"{}\"", request.raw)
    };
    let mut text = format!(
        "{head}\nnormalizedPath: {}\ntotalCandidates: {}\nreturnedCandidates: {}\ntruncated: {}\ncoverage: Static HTML file candidates in indexed scope; no effective theme fallback, active area, RequireJS map resolution, PHP semantics or runtime validation.",
        request.normalized,
        candidates.total,
        candidates.paths.len(),
        candidates.total > candidates.paths.len()
    );
    for path in &candidates.paths {
        let _ = write!(text, "\nfile: {path}");
    }
    if !candidates.incomplete.is_empty() {
        text.push_str("\nSome template source directories could not be read.");
        for path in &candidates.incomplete {
            let _ = write!(text, "\nincompleteSource: {path}");
        }
    }
    text
}
