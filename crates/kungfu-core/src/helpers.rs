use kungfu_types::context::Intent;
use kungfu_types::file::FileEntry;
use kungfu_types::symbol::{Symbol, SymbolKind};
use std::collections::{HashMap, HashSet};

pub(crate) fn detect_primary_language(files: &[FileEntry]) -> Option<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for f in files {
        if let Some(ref lang) = f.language {
            if is_code_language(lang) {
                *counts.entry(lang.clone()).or_default() += 1;
            }
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(lang, _)| lang)
}

pub(crate) fn truncate_text(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        text.to_string()
    } else {
        let head: String = text.chars().take(max_len).collect();
        format!("{}...", head)
    }
}

pub(crate) fn is_code_language(lang: &str) -> bool {
    matches!(
        lang,
        "rust"
            | "typescript"
            | "javascript"
            | "python"
            | "go"
            | "java"
            | "csharp"
            | "kotlin"
            | "c"
            | "cpp"
    )
}

pub(crate) fn detect_intent(words: &[&str]) -> Intent {
    for w in words {
        match *w {
            "find" | "where" | "locate" | "show" | "get" | "lookup" | "search" => {
                return Intent::Lookup
            }
            "bug" | "fix" | "error" | "crash" | "broken" | "fail" | "debug" | "wrong" | "issue"
            | "panic" => return Intent::Debug,
            "how" | "explain" | "understand" | "what" | "why" | "does" | "works" | "overview" => {
                return Intent::Understand
            }
            "impact" | "affects" | "uses" | "calls" | "callers" | "consumers" | "depends"
            | "dependents" | "change" | "refactor" | "rename" | "remove" | "delete" => {
                return Intent::Impact
            }
            _ => {}
        }
    }
    Intent::Lookup
}

pub(crate) fn is_stop_word(word: &str) -> bool {
    matches!(
        word,
        // English stop words
        "the" | "a" | "an" | "is" | "are" | "was" | "were" | "in" | "on" | "at" | "to"
            | "for" | "of" | "with" | "by" | "from" | "and" | "or" | "not" | "it" | "this"
            | "that" | "be" | "has" | "have" | "do" | "does" | "did" | "will" | "would"
            | "could" | "should" | "can" | "may" | "i" | "me" | "my" | "we"
            // Intent trigger words (already captured by detect_intent, noise in search)
            | "find" | "where" | "locate" | "show" | "get" | "lookup" | "search"
            | "bug" | "fix" | "crash" | "broken" | "debug" | "wrong" | "issue"
            | "how" | "explain" | "understand" | "what" | "why" | "works" | "overview"
            | "impact" | "affects" | "uses" | "calls" | "callers" | "consumers"
            | "depends" | "dependents" | "change" | "refactor" | "rename"
            | "remove" | "delete" | "implemented" | "work" | "system" | "break"
            | "new" | "add" | "create" | "make" | "build" | "implement" | "support" | "need"
            | "want" | "like" | "also" | "just" | "all" | "every" | "each" | "some" | "any"
    )
}

pub(crate) use kungfu_types::test_paths::is_test_path;

/// Weight of a vector hit for `EmbeddingStore::top_k_weighted`, applied
/// before the store's cut: the config factor for a config symbol or a config
/// file's vector, 1.0 for everything else (and for unknown ids). A symbol that
/// is no longer embeddable (a stale vector an older build left behind) weighs
/// 0.0 so it cannot take a fetch slot; consumers still drop it if it lands.
pub(crate) fn config_vector_weight(
    ranking: kungfu_search::ConfigRanking,
    symbol: Option<&Symbol>,
    file_path: Option<&str>,
) -> f32 {
    if symbol.is_some_and(|s| !crate::embeddings::is_embeddable_symbol(s)) {
        return 0.0;
    }
    let (is_config, path) = match (symbol, file_path) {
        (Some(s), _) => (s.kind.is_config(), s.path.as_str()),
        (None, Some(path)) => (
            kungfu_types::file::Language::from_path(std::path::Path::new(path)).is_config(),
            path,
        ),
        (None, None) => (false, ""),
    };
    ranking.factor(is_config, path) as f32
}

/// Per-symbol test check. The only signal available without the symbol table
/// is the file path; a function named `test_*` or `Test*` in a production file
/// is deliberately NOT a test (it is usually production code about tests, e.g.
/// `smart_test`). Inline `#[cfg(test)] mod tests` members need
/// [`test_symbol_ids`].
pub(crate) fn is_test_symbol(sym: &Symbol) -> bool {
    is_test_path(&sym.path)
}

/// Runnable test candidates: functions and methods of [`test_symbol_ids`].
/// Excludes the `mod tests` symbol itself and nested modules/classes; helpers
/// inside a test module remain (no `#[test]` marker is indexed).
pub(crate) fn test_fn_ids(symbols: &[Symbol]) -> HashSet<String> {
    let all = test_symbol_ids(symbols);
    symbols
        .iter()
        .filter(|s| {
            matches!(s.kind, SymbolKind::Function | SymbolKind::Method) && all.contains(&s.id)
        })
        .map(|s| s.id.clone())
        .collect()
}

/// Robust test detection over the whole symbol table: every symbol that lives
/// inside a module/class named `tests`/`test` (walking `parent_symbol_id`),
/// unioned with the [`is_test_symbol`] heuristic. Catches inline test modules
/// whose members have production-looking names.
pub(crate) fn test_symbol_ids(symbols: &[Symbol]) -> HashSet<String> {
    let by_id: HashMap<&str, &Symbol> = symbols.iter().map(|s| (s.id.as_str(), s)).collect();
    let is_test_container = |s: &Symbol| {
        matches!(s.kind, SymbolKind::Module | SymbolKind::Class)
            && kungfu_types::test_paths::is_test_module_name(&s.name)
    };

    let mut out = HashSet::new();
    for s in symbols {
        if is_test_symbol(s) || is_test_container(s) {
            out.insert(s.id.clone());
            continue;
        }
        // Walk ancestors; bound the climb so a malformed parent cycle can't spin.
        let mut cur = s.parent_symbol_id.as_deref();
        for _ in 0..32 {
            let Some(pid) = cur else { break };
            let Some(parent) = by_id.get(pid) else { break };
            if is_test_container(parent) {
                out.insert(s.id.clone());
                break;
            }
            cur = parent.parent_symbol_id.as_deref();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_lookup() {
        assert_eq!(detect_intent(&["find", "budget"]), Intent::Lookup);
        assert_eq!(detect_intent(&["where", "is", "config"]), Intent::Lookup);
        assert_eq!(detect_intent(&["show", "symbols"]), Intent::Lookup);
    }

    #[test]
    fn intent_debug() {
        assert_eq!(detect_intent(&["fix", "crash"]), Intent::Debug);
        assert_eq!(detect_intent(&["error", "parsing"]), Intent::Debug);
        assert_eq!(detect_intent(&["bug", "in", "indexer"]), Intent::Debug);
    }

    #[test]
    fn intent_understand() {
        assert_eq!(
            detect_intent(&["how", "does", "ranking"]),
            Intent::Understand
        );
        assert_eq!(detect_intent(&["explain", "budget"]), Intent::Understand);
        assert_eq!(
            detect_intent(&["what", "is", "context"]),
            Intent::Understand
        );
    }

    #[test]
    fn intent_impact() {
        assert_eq!(detect_intent(&["impact", "of", "change"]), Intent::Impact);
        assert_eq!(detect_intent(&["refactor", "budget"]), Intent::Impact);
        assert_eq!(detect_intent(&["rename", "symbol"]), Intent::Impact);
    }

    #[test]
    fn intent_default_is_lookup() {
        assert_eq!(detect_intent(&["foobar", "baz"]), Intent::Lookup);
    }

    #[test]
    fn stop_words_filtered() {
        assert!(is_stop_word("the"));
        assert!(is_stop_word("find"));
        assert!(is_stop_word("add"));
        assert!(!is_stop_word("budget"));
        assert!(!is_stop_word("parser"));
        assert!(!is_stop_word("language"));
    }

    #[test]
    fn primary_language_detection() {
        let files = vec![
            FileEntry {
                id: "1".into(),
                path: "a.rs".into(),
                extension: Some("rs".into()),
                language: Some("rust".into()),
                size: 100,
                hash: "h1".into(),
                indexed_at: Default::default(),
                tags: vec![],
                purpose: None,
                purpose_source: None,
                config_symbols_total: None,
                config_parse_errors: false,
            },
            FileEntry {
                id: "2".into(),
                path: "b.rs".into(),
                extension: Some("rs".into()),
                language: Some("rust".into()),
                size: 100,
                hash: "h2".into(),
                indexed_at: Default::default(),
                tags: vec![],
                purpose: None,
                purpose_source: None,
                config_symbols_total: None,
                config_parse_errors: false,
            },
            FileEntry {
                id: "3".into(),
                path: "c.py".into(),
                extension: Some("py".into()),
                language: Some("python".into()),
                size: 100,
                hash: "h3".into(),
                indexed_at: Default::default(),
                tags: vec![],
                purpose: None,
                purpose_source: None,
                config_symbols_total: None,
                config_parse_errors: false,
            },
        ];
        assert_eq!(detect_primary_language(&files), Some("rust".to_string()));
    }

    fn sym(id: &str, name: &str, kind: SymbolKind, parent: Option<&str>, path: &str) -> Symbol {
        Symbol {
            id: id.into(),
            file_id: "f1".into(),
            name: name.into(),
            kind,
            language: "rust".into(),
            path: path.into(),
            signature: None,
            span: kungfu_types::symbol::Span {
                start_line: 1,
                end_line: 5,
                start_col: 0,
                end_col: 0,
            },
            parent_symbol_id: parent.map(String::from),
            exported: false,
            visibility: None,
            doc_summary: None,
        }
    }

    #[test]
    fn production_fn_with_test_in_name_is_not_a_test() {
        for (name, path) in [
            ("smart_test", "crates/kungfu-core/src/review.rs"),
            ("count_test_symbols", "src/review.rs"),
            ("TestFoo", "pkg/x.go"),
            ("test_bar", "app/app.py"),
        ] {
            let s = sym("1", name, SymbolKind::Function, None, path);
            assert!(!is_test_symbol(&s), "{name} in {path}");
            assert!(!test_symbol_ids(&[s]).contains("1"), "{name} in {path}");
        }
    }

    #[test]
    fn test_fn_ids_excludes_module_symbol() {
        let symbols = vec![
            sym("mod", "tests", SymbolKind::Module, None, "src/a.rs"),
            sym("f", "checks", SymbolKind::Function, Some("mod"), "src/a.rs"),
            sym("p", "prod", SymbolKind::Function, None, "src/a.rs"),
        ];
        let ids = test_fn_ids(&symbols);
        assert_eq!(ids, HashSet::from(["f".to_string()]));
    }

    #[test]
    fn test_symbols_by_path() {
        for (name, path) in [
            ("TestFoo", "pkg/x_test.go"),
            ("test_bar", "app/test_x.py"),
            ("anything", "crates/a/tests/foo.rs"),
            ("it_works", "web/foo.test.ts"),
        ] {
            let s = sym("1", name, SymbolKind::Function, None, path);
            assert!(is_test_symbol(&s), "{name} in {path}");
        }
    }

    #[test]
    fn test_symbol_ids_catches_inline_test_module_members() {
        let symbols = vec![
            sym("mod", "tests", SymbolKind::Module, None, "src/indexer.rs"),
            // Production-looking name, but nested in the `tests` module.
            sym(
                "fn1",
                "read_for_index_skips_assets",
                SymbolKind::Function,
                Some("mod"),
                "src/indexer.rs",
            ),
            // Genuine production symbol, no test ancestry.
            sym(
                "fn2",
                "read_for_index",
                SymbolKind::Method,
                None,
                "src/indexer.rs",
            ),
        ];
        let ids = test_symbol_ids(&symbols);
        assert!(ids.contains("fn1"), "nested test fn should be flagged");
        assert!(ids.contains("mod"), "the test module itself is flagged");
        assert!(
            !ids.contains("fn2"),
            "production symbol must not be flagged"
        );
    }
}
