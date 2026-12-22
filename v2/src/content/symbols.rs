//! Parse one permitted source at a time. Traversal uses a cursor, not recursion.
use super::{FileRef, SharedGenerationEngine, Workspace, MAX_OUTPUT};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use tree_sitter::{Language, Node, Parser};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolRequest {
    pub reference: FileRef,
    pub query: Option<String>,
    pub kind: Option<String>,
    pub limit: Option<usize>,
}

fn grammar(name: &str) -> Option<(&'static str, Language)> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => ("rust", tree_sitter_rust::LANGUAGE.into()),
        "py" => ("python", tree_sitter_python::LANGUAGE.into()),
        "c" | "h" => ("c", tree_sitter_c::LANGUAGE.into()),
        "js" | "jsx" | "mjs" => ("javascript", tree_sitter_javascript::LANGUAGE.into()),
        _ => return None,
    })
}

fn declaration<'a>(node: Node<'a>, lang: &str) -> Option<(&'static str, Node<'a>)> {
    let (kind, field) = match (lang, node.kind()) {
        ("rust", "function_item") | ("python", "function_definition") => ("function", "name"),
        ("rust", "struct_item" | "enum_item" | "trait_item" | "type_item") => ("type", "name"),
        ("rust", "const_item" | "static_item") => ("variable", "name"),
        ("rust", "let_declaration") => ("variable", "pattern"),
        ("python", "class_definition") | ("javascript", "class_declaration") => ("class", "name"),
        ("python", "assignment") => ("variable", "left"),
        (
            "javascript",
            "function_declaration" | "method_definition" | "generator_function_declaration",
        ) => ("function", "name"),
        ("javascript", "variable_declarator") => {
            let value = node.child_by_field_name("value").map(|v| v.kind());
            if matches!(value, Some("arrow_function" | "function_expression")) {
                ("function", "name")
            } else {
                ("variable", "name")
            }
        }
        ("c", "struct_specifier" | "enum_specifier" | "union_specifier") => {
            node.child_by_field_name("body")?;
            ("type", "name")
        }
        ("c", "function_definition" | "declaration" | "type_definition") => {
            let mut value = node.child_by_field_name("declarator")?;
            let mut kind = match node.kind() {
                "function_definition" => "function",
                "type_definition" => "type",
                _ => "variable",
            };
            while let Some(inner) = value.child_by_field_name("declarator") {
                if value.kind() == "function_declarator" {
                    kind = "function";
                }
                value = inner;
            }
            return Some((kind, value));
        }
        _ => return None,
    };
    let name = node.child_by_field_name(field)?;
    matches!(
        name.kind(),
        "identifier" | "type_identifier" | "property_identifier" | "private_property_identifier"
    )
    .then_some((kind, name))
}

pub(super) fn extract(
    name: &str,
    text: &str,
    request: &SymbolRequest,
) -> Result<Value, &'static str> {
    let (language, grammar) = grammar(name).ok_or("UNSUPPORTED_LANGUAGE")?;
    let limit = request.limit.unwrap_or(50);
    let query = request.query.as_deref().unwrap_or_default().to_lowercase();
    if !(1..=100).contains(&limit)
        || query.len() > 256
        || !matches!(
            request.kind.as_deref(),
            None | Some("function" | "class" | "type" | "variable")
        )
    {
        return Err("INVALID_SYMBOL_QUERY");
    }
    let mut parser = Parser::new();
    parser.set_language(&grammar).map_err(|_| "GRAMMAR_ERROR")?;
    let tree = parser.parse(text, None).ok_or("PARSE_FAILED")?;
    let mut cursor = tree.walk();
    let mut symbols = Vec::new();
    let mut remaining = MAX_OUTPUT;
    let mut truncated = false;
    'visit: loop {
        let node = cursor.node();
        if let Some((kind, ident)) = declaration(node, language) {
            let label = ident.utf8_text(text.as_bytes()).map_err(|_| "BAD_NAME")?;
            if !label.is_empty()
                && request.kind.as_deref().is_none_or(|filter| filter == kind)
                && label.to_lowercase().contains(&query)
            {
                if symbols.len() == limit || label.len() > remaining {
                    truncated = true;
                    break;
                }
                remaining -= label.len();
                symbols.push(json!({
                    "name":label, "kind":kind,
                    "start_line":node.start_position().row + 1,
                    "end_line":node.end_position().row + 1
                }));
            }
        }
        if !cursor.goto_first_child() {
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'visit;
                }
            }
        }
    }
    Ok(json!({
        "reference": request.reference, "language":language, "symbols":symbols,
        "count":symbols.len(), "truncated":truncated, "parse_errors":tree.root_node().has_error()
    }))
}

impl Workspace {
    pub fn symbols(
        &self,
        engine: &SharedGenerationEngine,
        request: SymbolRequest,
    ) -> Result<Value, &'static str> {
        let (name, text) = self.load(engine, request.reference)?;
        extract(&name, &text, &request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> SymbolRequest {
        SymbolRequest {
            reference: FileRef {
                session: uuid::Uuid::new_v4(),
                generation: 1,
                file_id: 0,
            },
            kind: None,
            query: None,
            limit: None,
        }
    }

    #[test]
    fn declarations_are_language_aware_and_ignore_comments() {
        let cases = [
            ("a.rs", "// fn fake() {}\nfn run(){ let value = 1; }"),
            ("a.py", "# def fake(): pass\ndef run():\n    value = 1"),
            (
                "a.js",
                "// function fake() {}\nconst run = () => { const value = 1; };",
            ),
            (
                "a.c",
                "/* int fake(){} */\nint run(void){ int value = 1; return value; }",
            ),
        ];
        for (file, source) in cases {
            let result = extract(file, source, &request()).unwrap();
            assert_eq!(result["count"], 2, "{file}: {result}");
            assert_eq!(result["symbols"][0]["name"], "run");
            assert_eq!(result["symbols"][0]["kind"], "function");
            assert_eq!(result["symbols"][0]["start_line"], 2);
            assert_eq!(result["symbols"][1]["name"], "value");
            assert_eq!(result["symbols"][1]["kind"], "variable");
        }
    }

    #[test]
    fn class_filters_limit_and_syntax_errors_are_explicit() {
        let mut req = request();
        req.query = Some("WID".into());
        req.kind = Some("class".into());
        req.limit = Some(1);
        let src = "class Widget:\n    pass\nclass Wide:\n    pass\n";
        let result = extract("a.py", src, &req).unwrap();
        assert_eq!(result["symbols"][0]["name"], "Widget");
        assert_eq!(result["symbols"][0]["end_line"], 2);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["parse_errors"], false);
        let broken = extract("a.rs", "fn unfinished(", &req).unwrap();
        assert_eq!(broken["parse_errors"], true);
        assert!(extract("a.txt", src, &req).is_err());
    }
}
