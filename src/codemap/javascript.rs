//! JavaScript/JSX codemap extraction using tree-sitter.
//!
//! Uses the TSX parser: JavaScript has no `<T>expr` casts for its JSX to clash
//! with, and `.js` files commonly contain JSX.

use super::{ExtractOptions, Extraction};
use crate::filter::Language;

/// Extract imports and declarations from JavaScript/JSX source code.
pub fn extract(
    content: &str,
    _language: Language,
    options: &ExtractOptions,
) -> Result<Extraction, String> {
    super::typescript::extract(content, Language::Tsx, options)
}

#[cfg(test)]
mod tests {
    use super::super::Declaration;
    use super::*;

    #[test]
    fn test_extract_js_function() {
        let code = r"
export function greet(name) {
    return `Hello, ${name}`;
}
";
        let (_, decls) = extract(code, Language::JavaScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name(), "greet");
    }

    #[test]
    fn test_extract_js_class() {
        let code = r"
export class Handler {
    async handle(req) {
        return new Response();
    }
}
";
        let (_, decls) = extract(code, Language::JavaScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Class { name, .. } => {
                assert_eq!(name, "Handler");
            }
            _ => panic!("expected class"),
        }
    }

    #[test]
    fn test_extract_js_import() {
        let code = r"
import { useState } from 'react';
";
        let (imports, _) = extract(code, Language::JavaScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "react");
    }

    #[test]
    fn test_jsx_in_js_file() {
        let code =
            "export function List({ items }) { return (<ul>{items.map(i => <li>{i}</li>)}</ul>); }
export const Card = ({ t }) => <div>{t}</div>;
export function After(x) { return x; }
export class Panel extends React.Component { render() { return <div>{this.props.t}</div>; } }";
        let extraction = extract(code, Language::JavaScript, &ExtractOptions::default()).unwrap();
        assert_eq!(extraction.parse_error, None);
        let headers: Vec<_> = extraction.declarations.iter().map(|d| d.header()).collect();
        assert_eq!(
            headers,
            [
                "export function List({ items })",
                "export const Card = ({ t }) => ...",
                "export function After(x)",
                "export class Panel extends React.Component",
            ]
        );
    }
}
