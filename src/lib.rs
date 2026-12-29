//! Markdown parser plugin — full-parse mode on the tree-sitter-md BLOCK grammar (issue
//! #44). The block grammar alone covers the review-relevant structure: sections (heading +
//! body), fenced code blocks with their info string, lists, block quotes, tables. Inline
//! spans are left as raw `inline` leaves whose text becomes the heading / paragraph label,
//! which is enough for semantic identity without the second inline pass.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    ts_convert::{convert_semantic, node_to_cst},
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const LANGUAGE_ID: &str = "markdown";
const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

const DEFAULT_OLD: &str = "# Title\n\nIntro paragraph.\n\n## Usage\n\nRun the tool.\n";
const DEFAULT_NEW: &str =
    "# Title\n\nIntro paragraph.\n\n## Usage\n\nRun the tool with flags.\n\n## License\n\nMIT.\n";

// Block-grammar node types that carry review meaning. Markers, delimiters and whitespace
// are dropped (they are not in this list and have no semantic children).
const SEMANTIC_TYPES: &[&str] = &[
    "document",
    "section",
    "atx_heading",
    "setext_heading",
    "paragraph",
    "fenced_code_block",
    "indented_code_block",
    "html_block",
    "list",
    "list_item",
    "block_quote",
    "pipe_table",
    "pipe_table_header",
    "pipe_table_row",
    "thematic_break",
    // Front matter. tree-sitter-md enables its YAML (`---`) and TOML (`+++`) metadata
    // extensions by default; leaving them out of this list dropped the block, and every
    // edit inside it was reported as style-only (#4).
    "minus_metadata",
    "plus_metadata",
    "link_reference_definition",
    "block_continuation",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

/// Front-matter blocks recognised by the grammar's default metadata extensions.
fn is_metadata(node_type: &str) -> bool {
    matches!(node_type, "minus_metadata" | "plus_metadata")
}

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(path)
}

const MARKDOWN_EXTENSIONS: &[&str] = &[".md", ".markdown", ".mdown", ".mkd", ".mkdn"];

fn detect_language_impl(filename: &str, _content: &str) -> String {
    let name = basename(filename).to_lowercase();
    if MARKDOWN_EXTENSIONS.iter().any(|ext| name.ends_with(ext)) {
        LANGUAGE_ID.to_string()
    } else {
        String::new()
    }
}

/// The human name of a heading / paragraph / list item: the text of its `inline` content
/// node. The block grammar leaves inline spans as `inline` leaves; markers like `#`, `=`
/// and list bullets are SEPARATE leaves, so we must target `inline` specifically rather
/// than the first leaf (which would be the marker). Never truncated: core compares labels, so
/// a cut label hides any edit past the cut (#6). Display layers shorten long labels.
fn inline_text(node: &CstNode) -> Option<String> {
    fn find_inline(node: &CstNode) -> Option<String> {
        if node.node_type == "inline" {
            let text = node.text_or_empty().trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
        for child in &node.children {
            if let Some(text) = find_inline(child) {
                return Some(text);
            }
        }
        None
    }
    if let Some(text) = find_inline(node) {
        return Some(text);
    }
    // Fallback: first leaf that is not a pure marker run (`#`, `=`, `-`, `*`, `+`, `>`).
    fn first_content_leaf(node: &CstNode) -> Option<String> {
        if node.is_leaf() {
            let text = node.text_or_empty().trim();
            let is_marker = !text.is_empty()
                && text
                    .chars()
                    .all(|c| matches!(c, '#' | '=' | '-' | '*' | '+' | '>'));
            if !text.is_empty() && !is_marker {
                return Some(text.to_string());
            }
        }
        for child in &node.children {
            if let Some(text) = first_content_leaf(child) {
                return Some(text);
            }
        }
        None
    }
    first_content_leaf(node)
}

/// The source of a node with its runs of white space as one space: how the lines of an HTML block
/// or a definition break is layout.
fn source_text(node: &CstNode, lines: &[&str]) -> String {
    let (first, last) = (node.start_line as usize, node.end_line as usize);
    let mut text = String::new();
    for row in first..=last {
        let line = lines.get(row).copied().unwrap_or("");
        let from = if row == first { node.start_col as usize } else { 0 };
        let to = if row == last { node.end_col as usize } else { line.len() };
        text.push_str(line.get(from..to.min(line.len())).unwrap_or(""));
        text.push(' ');
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drops the empty nodes that the grammar puts where a line goes on: after a list item, a quote or
/// an HTML block. A blank line more is no change. In a code block they hold the indent of a line,
/// which the host reads.
fn drop_continuations(node: &mut CstNode) {
    if matches!(node.node_type.as_str(), "fenced_code_block" | "indented_code_block") {
        return;
    }
    node.children.retain(|child| child.node_type != "block_continuation");
    node.children.iter_mut().for_each(drop_continuations);
}

fn label_for(node: &CstNode, lines: &[&str]) -> String {
    match node.node_type.as_str() {
        // The text of its cells: `Name | Size`. How a row is padded is layout.
        "pipe_table_header" | "pipe_table_row" => {
            let cells = node.children.iter().filter(|child| child.node_type == "pipe_table_cell");
            return cells.map(|cell| source_text(cell, lines)).collect::<Vec<_>>().join(" | ");
        }
        "html_block" | "link_reference_definition" => return source_text(node, lines),
        // `***`, `_ _ _` and `-----` are the same line across the page.
        "thematic_break" => return "---".to_string(),
        // The first number of a list is shown on the page. The later ones are not read.
        "list" => {
            let first = node.children.first().and_then(|item| item.children.first());
            let marker = first.map_or("", |marker| marker.text_or_empty()).trim();
            let number = marker.trim_end_matches(['.', ')']).trim_start_matches('0');
            return match number {
                "" if marker.starts_with('0') => "list from 0".to_string(),
                "1" => "list".to_string(),
                _ if number.bytes().all(|b| b.is_ascii_digit()) && !number.is_empty() => format!("list from {number}"),
                _ => "list".to_string(),
            };
        }
        "list_item" => {
            let text = inline_text(node).unwrap_or_else(|| node.node_type.clone());
            let has = |kind: &str| node.children.iter().any(|child| child.node_type == kind);
            return if has("task_list_marker_checked") {
                format!("[x] {text}")
            } else if has("task_list_marker_unchecked") {
                format!("[ ] {text}")
            } else {
                text
            };
        }
        _ => {}
    }
    // Front matter (`---` YAML / `+++` TOML at the top of the file) is one opaque leaf. Its
    // label is the whole block: it is the only carrier of the block's content.
    if is_metadata(&node.node_type) {
        return node.text_or_empty().trim().to_string();
    }
    if node.is_leaf() {
        return node.text_or_empty().trim().to_string();
    }
    match node.node_type.as_str() {
        // A section is identified by its heading text — the identity the #36 stage wants.
        "section" => {
            for child in &node.children {
                if child.node_type == "atx_heading" || child.node_type == "setext_heading" {
                    if let Some(text) = inline_text(child) {
                        return text;
                    }
                }
            }
            LANGUAGE_ID.to_string()
        }
        "atx_heading" | "setext_heading" | "paragraph" | "block_quote" => {
            inline_text(node).unwrap_or_else(|| node.node_type.clone())
        }
        // Info string (the fence language) names a code block; falls back to "code".
        "fenced_code_block" => {
            for child in &node.children {
                if child.node_type == "info_string" {
                    let text = child.text_or_empty().trim();
                    if !text.is_empty() {
                        return format!("code:{text}");
                    }
                }
            }
            "code".to_string()
        }
        _ => node.node_type.clone(),
    }
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_md_025::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load markdown block grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "tree-sitter failed to parse markdown".to_string())?;
    Ok(node_to_cst(tree.root_node(), source.as_bytes()))
}

fn process_impl(source: &str) -> String {
    let cst = match parse_source(source) {
        Ok(cst) => cst,
        Err(err) => return format!(r#"{{"error":"{}"}}"#, err),
    };
    let mut cst = cst;
    drop_continuations(&mut cst);
    let lines: Vec<&str> = source.split('\n').collect();
    let label = |node: &CstNode| label_for(node, &lines);
    let mut memo = std::collections::HashMap::new();
    let node = convert_semantic(&cst, "0", &mut memo, &is_semantic, &label).unwrap_or_else(|| {
        SemanticNodeBuilder::new("0", "document", LANGUAGE_ID, 0, 0, 0, 0, "0").build()
    });
    match serde_json::to_string(&node) {
        Ok(serialized) => serialized,
        Err(err) => format!(r#"{{"error":"Serialisation error: {}"}}"#, err),
    }
}

struct MarkdownParser;

impl Guest for MarkdownParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }

    fn grammar_id() -> String {
        LANGUAGE_ID.to_string()
    }

    fn detect_language(filename: String, content: String) -> String {
        detect_language_impl(&filename, &content)
    }

    fn preprocess_source(source: String) -> String {
        source
    }

    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: DEFAULT_OLD.to_string(),
            new: DEFAULT_NEW.to_string(),
        }
    }

    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }

    fn trivia_node_types() -> Vec<String> {
        vec![]
    }

    fn language_ids() -> Vec<String> {
        vec![LANGUAGE_ID.to_string()]
    }

    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }

    fn priority() -> i32 {
        5
    }
}

export!(MarkdownParser);

#[cfg(test)]
mod tests {
    use super::*;

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: process_impl,
        detect_fn: detect_language_impl,
        detect_cases: [
            ("README.md", "", "markdown"),
            ("docs/GUIDE.MARKDOWN", "", "markdown"),
            ("notes.txt", "", ""),
            ("page.mdx", "", ""),
        ],
        grammar_id: "markdown",
        language_ids: ["markdown"],
        samples: [DEFAULT_OLD, DEFAULT_NEW],
        exported_grammar_id: MarkdownParser::grammar_id,
        exported_language_ids: MarkdownParser::language_ids,
    }

    fn labels_by_type(node: &SemanticNode, node_type: &str, out: &mut Vec<String>) {
        if node.node_type == node_type {
            out.push(node.label.clone());
        }
        for child in &node.children {
            labels_by_type(child, node_type, out);
        }
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert_eq!(MarkdownParser::get_parser_mode(), ParserMode::FullParse);
    }

    #[test]
    fn detects_markdown_extensions() {
        assert_eq!(detect_language_impl("README.md", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("docs/guide.markdown", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("main.rs", ""), "");
    }

    #[test]
    fn process_returns_valid_json_with_sections() {
        let parsed = process_impl(DEFAULT_NEW);
        intentumdiff_plugin_sdk::testing::assert_valid_json(&parsed, LANGUAGE_ID);
        let root: SemanticNode = serde_json::from_str(&parsed).unwrap();
        let mut sections = Vec::new();
        labels_by_type(&root, "section", &mut sections);
        assert!(sections.contains(&"Title".to_string()), "sections: {sections:?}");
        assert!(sections.contains(&"Usage".to_string()), "sections: {sections:?}");
        assert!(sections.contains(&"License".to_string()), "sections: {sections:?}");
    }

    #[test]
    fn fenced_code_block_labels_with_its_language() {
        let parsed = process_impl("# T\n\n```rust\nfn main() {}\n```\n");
        let root: SemanticNode = serde_json::from_str(&parsed).unwrap();
        let mut fences = Vec::new();
        labels_by_type(&root, "fenced_code_block", &mut fences);
        assert_eq!(fences, vec!["code:rust".to_string()]);
    }

    fn top_level(source: &str) -> Vec<(String, String, u32, u32)> {
        let root: SemanticNode = serde_json::from_str(&process_impl(source)).unwrap();
        root.children
            .iter()
            .map(|n| (n.node_type.clone(), n.label.clone(), n.position.start_line, n.position.end_line))
            .collect()
    }

    // buchochelliq-labs/intentumdiff-markdown-parser#4: a leading `---` block is front
    // matter (the grammar's default YAML metadata extension). It was dropped from the
    // tree, so `---\nFoo\n---\nBar\n` -> `---\nFoox\n---\nBar\n` was style-only.
    #[test]
    fn front_matter_is_kept_and_its_edits_change_the_tree() {
        let entry = |t: &str, l: &str, s: u32, e: u32| (t.to_string(), l.to_string(), s, e);
        assert_eq!(
            top_level("---\nFoo\n---\nBar\n"),
            vec![
                entry("minus_metadata", "---\nFoo\n---", 0, 3),
                entry("section", "markdown", 3, 4),
            ]
        );
        assert_eq!(top_level("---\n---\n"), vec![entry("minus_metadata", "---\n---", 0, 2)]);
        assert_eq!(
            top_level("+++\ntitle = \"x\"\n+++\n"),
            vec![entry("plus_metadata", "+++\ntitle = \"x\"\n+++", 0, 3)]
        );
        let old: SemanticNode = serde_json::from_str(&process_impl("---\nFoo\n---\nBar\n")).unwrap();
        let new: SemanticNode = serde_json::from_str(&process_impl("---\nFoox\n---\nBar\n")).unwrap();
        assert_ne!(old.children[0].label, new.children[0].label);
        assert_ne!(old.children[0].structural_hash, new.children[0].structural_hash);
        // The label is the whole block, so an edit past 120 characters still changes it.
        let long: String = (0..12).map(|i| format!("key{i}: value number {i}\n")).collect();
        let a = format!("---\n{long}last: one\n---\n# Doc\n");
        let b = format!("---\n{long}last: two\n---\n# Doc\n");
        assert_ne!(top_level(&a)[0].1, top_level(&b)[0].1);
    }

    // buchochelliq-labs/intentumdiff-markdown-parser#6: paragraph, heading and list labels
    // were cut to 120 characters, and core compares labels, so a word changed past that
    // point was reported as style-only.
    #[test]
    fn edits_past_120_characters_change_the_label() {
        let long = "word ".repeat(40); // 200 characters
        let cases = [
            ("paragraph", format!("# T\n\n{long}old end\n"), format!("# T\n\n{long}new end\n")),
            ("atx_heading", format!("# {long}old end\n"), format!("# {long}new end\n")),
            ("list_item", format!("- {long}old end\n"), format!("- {long}new end\n")),
            ("block_quote", format!("> {long}old end\n"), format!("> {long}new end\n")),
        ];
        for (node_type, old, new) in cases {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            labels_by_type(&serde_json::from_str(&process_impl(&old)).unwrap(), node_type, &mut a);
            labels_by_type(&serde_json::from_str(&process_impl(&new)).unwrap(), node_type, &mut b);
            assert_eq!(a.len(), 1, "{node_type}: {a:?}");
            assert!(a[0].ends_with("old end"), "{node_type} label is cut: {:?}", a[0]);
            assert_ne!(a, b, "{node_type}: an edit past 120 characters must change the label");
        }
        // The fence language is not cut either.
        let info = format!("python {}", "x".repeat(60));
        let mut fences = Vec::new();
        labels_by_type(
            &serde_json::from_str(&process_impl(&format!("```{info}\nprint(1)\n```\n"))).unwrap(),
            "fenced_code_block",
            &mut fences,
        );
        assert_eq!(fences, vec![format!("code:{info}")]);
    }

    fn labels(source: &str, node_type: &str) -> Vec<String> {
        let mut out = Vec::new();
        labels_by_type(&serde_json::from_str(&process_impl(source)).unwrap(), node_type, &mut out);
        out
    }

    /// These nodes were labelled with their own kind, so an edit in one was reviewed as no change.
    #[test]
    fn rows_tasks_links_and_html_are_labelled_with_their_text() {
        let table = "| Name | Size \\| kB |\n|---|:-:|\n| `a` |  1  |\n|| 2 |\n";
        assert_eq!(labels(table, "pipe_table_header"), ["Name | Size \\| kB"]);
        assert_eq!(labels(table, "pipe_table_row")[0], "`a` | 1");
        assert_eq!(labels("a|b\n-|-\nc|d\n", "pipe_table_row"), ["c | d"]);
        assert_eq!(labels("- [ ] a\n- [X] b\n- c\n", "list_item"), ["[ ] a", "[x] b", "c"]);
        assert_eq!(labels("[a]: http://b\n  \"c\"\n", "link_reference_definition"), ["[a]: http://b \"c\""]);
        assert_eq!(labels("<div>\n  <b>x</b>\n</div>\n", "html_block"), ["<div> <b>x</b> </div>"]);
    }

    #[test]
    fn a_list_is_labelled_with_a_first_number_other_than_one() {
        for (source, label) in [
            ("1. a\n2. b\n", "list"),
            ("1. a\n1. b\n", "list"),
            ("3. a\n4. b\n", "list from 3"),
            ("03) a\n", "list from 3"),
            ("0. a\n", "list from 0"),
            ("- a\n", "list"),
            ("* 3\n", "list"),
        ] {
            assert_eq!(labels(source, "list"), [label], "{source:?}");
        }
    }

    #[test]
    fn every_thematic_break_has_one_label() {
        assert_eq!(labels("a\n\n***\n\n_ _ _\n\n-----\n", "thematic_break"), ["---"; 3]);
    }

    #[test]
    fn a_blank_line_more_is_no_change() {
        let hash = |source: &str| {
            serde_json::from_str::<SemanticNode>(&process_impl(source)).unwrap().structural_hash
        };
        for (source, more) in [
            ("- a\n- b\n\nc\n", "- a\n- b\n\n\nc\n"),
            ("> a\n\nb\n", "> a\n\n\nb\n"),
            ("- a\n", "- a\n\n"),
        ] {
            assert!(labels(more, "block_continuation").is_empty());
            assert_eq!(hash(source), hash(more), "{source:?}");
        }
        // The host needs them where they are the indent of a line of code.
        assert!(!labels("> ```\n> a\n> ```\n", "block_continuation").is_empty());
    }

    #[test]
    fn adding_a_section_changes_the_root_hash() {
        let old: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_OLD)).unwrap();
        let new: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_NEW)).unwrap();
        assert_ne!(old.structural_hash, new.structural_hash);
    }
}
