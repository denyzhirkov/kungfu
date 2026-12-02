use crate::KungfuService;
use anyhow::Result;
use kungfu_embed::{
    append_vector, default_models_dir, open_default_engine, text_digest, EmbeddingManifest,
    DEFAULT_DIM, DEFAULT_MODEL_ID, INFERENCE_COMPILED,
};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize)]
pub struct EmbeddingsStatus {
    /// Vector search is usable: inference compiled, weights installed, and at least
    /// one embeddable symbol has a vector.
    pub ready: bool,
    pub model_id: String,
    pub dim: usize,
    pub inference_compiled: bool,
    pub weights_installed: bool,
    pub index_present: bool,
    /// Raw symbol vectors (`s:` rows) in the store, live or stale.
    pub indexed_vectors: usize,
    /// File-level vectors (path + purpose + tags) alongside symbol vectors.
    pub indexed_file_vectors: usize,
    /// Every symbol in the index, embeddable or not.
    pub indexed_symbols: usize,
    /// Symbols that get a vector (see [`is_embeddable_symbol`]) — the coverage
    /// denominator.
    pub embeddable_symbols: usize,
    /// Embeddable symbols that have a vector — the coverage numerator.
    pub embedded_symbols: usize,
    /// `indexed_vectors - embedded_symbols`: rows whose symbol is gone or no longer
    /// embeddable. Never served; pruned by the next sync or build.
    pub stale_vectors: usize,
    /// A store exists and some embeddable symbols have no vector.
    pub lagging: bool,
    pub models_dir: String,
    /// One-line hint for the agent on what to do next, if anything.
    pub hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmbeddingsBuildResult {
    pub embedded: usize,
    pub total_in_store: usize,
    pub skipped_up_to_date: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmbeddingsSyncResult {
    /// "synced" | "up_to_date" | "no_store" (never built — sync won't auto-opt-in)
    /// | "no_engine" (feature off or weights missing — sync won't auto-download)
    pub status: String,
    pub embedded: usize,
    pub pruned: usize,
    pub compacted: bool,
}

/// The text a symbol is embedded as: name + signature + doc summary.
fn symbol_embed_text(s: &kungfu_types::symbol::Symbol) -> String {
    let mut t = s.name.clone();
    if let Some(ref sig) = s.signature {
        t.push(' ');
        t.push_str(sig);
    }
    if let Some(ref doc) = s.doc_summary {
        t.push(' ');
        t.push_str(doc);
    }
    t
}

/// Whether a symbol gets a vector. A Rust `impl` block carries no signature, so
/// its text would be the bare type name — a duplicate of the type's own vector
/// that crowds real hits out of top-K. An impl with a doc comment keeps its
/// vector: the doc is meaning the type's vector does not have.
pub(crate) fn is_embeddable_symbol(s: &kungfu_types::symbol::Symbol) -> bool {
    !(matches!(s.kind, kungfu_types::symbol::SymbolKind::Impl)
        && s.signature.is_none()
        && s.doc_summary.is_none())
}

/// Symbol vector coverage of the current index, counted by id: a vector whose
/// symbol is gone or no longer embeddable is stale, not coverage. Raw row counts
/// would let stale rows hide symbols that have no vector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SymbolCoverage {
    /// Embeddable symbols that have a vector.
    pub embedded: usize,
    pub embeddable: usize,
    /// Symbol vectors with no embeddable symbol behind them.
    pub stale_vectors: usize,
}

impl SymbolCoverage {
    /// `has_vector` answers for one symbol id; `symbol_vectors` is the store's raw
    /// `s:` row count.
    pub(crate) fn compute(
        symbols: &[kungfu_types::symbol::Symbol],
        has_vector: impl Fn(&str) -> bool,
        symbol_vectors: usize,
    ) -> Self {
        let (mut embeddable, mut embedded) = (0, 0);
        for s in symbols.iter().filter(|s| is_embeddable_symbol(s)) {
            embeddable += 1;
            if has_vector(&s.id) {
                embedded += 1;
            }
        }
        Self {
            embedded,
            embeddable,
            stale_vectors: symbol_vectors.saturating_sub(embedded),
        }
    }

    pub(crate) fn lagging(&self) -> bool {
        self.embedded < self.embeddable
    }

    pub(crate) fn stale_note(&self) -> Option<String> {
        (self.stale_vectors > 0).then(|| {
            format!(
                "{} stale vectors (symbols no longer indexed or no longer embedded) are \
                 ignored; the next sync or `kungfu embeddings build` prunes them",
                self.stale_vectors
            )
        })
    }
}

/// The store-dependent part of the status hint, once the engine is usable. `cov`
/// is `Err` with the reason when the symbol table could not be read: coverage is
/// then unknown, not zero, so no row is called stale.
fn coverage_hint(
    index_present: bool,
    symbol_vectors: usize,
    cov: Result<&SymbolCoverage, &str>,
) -> String {
    let cov = match cov {
        Ok(cov) => cov,
        Err(reason) => {
            return format!("symbol table unreadable ({reason}); run `kungfu index` to rebuild it")
        }
    };
    if cov.embeddable == 0 {
        let base = "no embeddable symbols in the index; run `kungfu index`".to_string();
        return match cov.stale_note() {
            Some(note) => format!("{base}; {note}"),
            None => base,
        };
    }
    if !index_present || symbol_vectors == 0 {
        return "vectors not built; run `kungfu embeddings build` after `kungfu index`".to_string();
    }
    let base = if cov.lagging() {
        format!(
            "{}/{} embeddable symbols have vectors; rerun `kungfu embeddings build` to catch up",
            cov.embedded, cov.embeddable
        )
    } else {
        "ready — semantic_search will use vector top-K".to_string()
    };
    match cov.stale_note() {
        Some(note) => format!("{base}; {note}"),
        None => base,
    }
}

/// The text a file is embedded as: path + authored purpose + heuristic tags.
/// Files with neither purpose nor tags carry no semantic text beyond the path
/// (already reachable via find_files) and are not embedded.
fn file_embed_text(f: &kungfu_types::file::FileEntry) -> Option<String> {
    if f.purpose.is_none() && f.tags.is_empty() {
        return None;
    }
    let mut t = f.path.clone();
    if let Some(ref purpose) = f.purpose {
        t.push(' ');
        t.push_str(purpose);
    }
    if !f.tags.is_empty() {
        t.push(' ');
        t.push_str(&f.tags.join(" "));
    }
    Some(t)
}

/// (id, text) pairs for everything embeddable: symbols passing
/// [`is_embeddable_symbol`] plus files that have a purpose or tags. Ids left out
/// here are pruned from an existing store on the next build/sync. Id prefixes
/// (`s:` / `f:`) keep the spaces distinct in the shared vector store.
fn embeddable_texts(
    symbols: &[kungfu_types::symbol::Symbol],
    files: &[kungfu_types::file::FileEntry],
) -> Vec<(String, String)> {
    let mut texts: Vec<(String, String)> = symbols
        .iter()
        .filter(|s| is_embeddable_symbol(s))
        .map(|s| (s.id.clone(), symbol_embed_text(s)))
        .collect();
    texts.extend(
        files
            .iter()
            .filter_map(|f| file_embed_text(f).map(|t| (f.id.clone(), t))),
    );
    texts
}

/// The store's vector ids: symbol ids kept as a set (live coverage intersects it
/// with the current symbol table, which changes without the manifest changing),
/// file vectors only counted.
#[derive(Debug, PartialEq, Eq)]
struct VectorIds {
    symbols: HashSet<String>,
    file_vectors: usize,
}

/// Last manifest stamp (path, mtime, byte length) and its vector ids. The manifest
/// holds an entry per vector, so parsing it on every status poll would dominate
/// project_status; it only changes when a build or sync rewrites it.
type IdsCache = Option<(PathBuf, SystemTime, u64, Arc<VectorIds>)>;
static VECTOR_IDS: Mutex<IdsCache> = Mutex::new(None);

/// Symbol vector ids and the file vector count — they share the store, so kept
/// apart to keep the symbol-coverage hint truthful. `None` when no readable
/// manifest exists.
fn vector_ids(index_dir: &Path) -> Option<Arc<VectorIds>> {
    let path = EmbeddingManifest::manifest_path(index_dir);
    let meta = std::fs::metadata(&path).ok()?;
    let stamp = meta.modified().ok().map(|m| (m, meta.len()));
    if let (Some((mtime, len)), Ok(cache)) = (stamp, VECTOR_IDS.lock()) {
        if let Some((p, m, l, ids)) = cache.as_ref() {
            if *p == path && *m == mtime && *l == len {
                return Some(Arc::clone(ids));
            }
        }
    }
    let manifest = EmbeddingManifest::load(index_dir).ok().flatten()?;
    let ids = Arc::new(VectorIds {
        symbols: manifest
            .offsets
            .keys()
            .filter(|id| id.starts_with("s:"))
            .cloned()
            .collect(),
        file_vectors: manifest
            .offsets
            .keys()
            .filter(|id| id.starts_with("f:"))
            .count(),
    });
    if let (Some((mtime, len)), Ok(mut cache)) = (stamp, VECTOR_IDS.lock()) {
        *cache = Some((path, mtime, len, Arc::clone(&ids)));
    }
    Some(ids)
}

/// Live coverage of `symbols` by the store's ids (`None`: no readable manifest).
/// Exact on every poll: the id set is cached per manifest stamp, the
/// intersection is O(symbols) set lookups.
fn store_coverage(
    ids: Option<&VectorIds>,
    symbols: &[kungfu_types::symbol::Symbol],
) -> SymbolCoverage {
    SymbolCoverage::compute(
        symbols,
        |id| ids.is_some_and(|v| v.symbols.contains(id)),
        ids.map_or(0, |v| v.symbols.len()),
    )
}

impl EmbeddingsStatus {
    /// The stale-vector note with its next action, or `None` when there are none.
    pub fn stale_note(&self) -> Option<String> {
        SymbolCoverage {
            embedded: self.embedded_symbols,
            embeddable: self.embeddable_symbols,
            stale_vectors: self.stale_vectors,
        }
        .stale_note()
    }
}

impl KungfuService {
    /// Report whether semantic vector search is wired up end-to-end and, if not, which
    /// step is missing. Always succeeds — designed so agents can ask "are we ready?"
    /// without crashing on partial setups.
    pub fn embeddings_status(&self) -> Result<EmbeddingsStatus> {
        // No engine load here: status is polled (project_status, build progress) and
        // loading the model on every call pegged CPU.
        let inference_compiled = INFERENCE_COMPILED;

        let models_dir = default_models_dir();
        let weights_dir = models_dir.join(DEFAULT_MODEL_ID.replace('/', "--"));
        // The engine needs all three files; any one missing means it cannot load.
        let weights_installed = ["config.json", "tokenizer.json", "model.safetensors"]
            .iter()
            .all(|f| weights_dir.join(f).exists());
        // This process's read paths keep whatever engine they first resolved: a noop
        // cached before the model was installed stays until restart.
        let engine_stale =
            weights_installed && kungfu_embed::shared_engine_is_real() == Some(false);

        let ids = vector_ids(&self.project.index_dir());
        let index_present = ids.is_some();
        let indexed_vectors = ids.as_ref().map_or(0, |v| v.symbols.len());
        let indexed_file_vectors = ids.as_ref().map_or(0, |v| v.file_vectors);

        let symbols = self.store.symbols_arc().map_err(|e| e.to_string());
        let indexed_symbols = symbols.as_ref().map_or(0, |s| s.len());
        let live = symbols
            .as_ref()
            .map(|s| store_coverage(ids.as_deref(), s))
            .map_err(String::as_str);
        // Unknown coverage reports as zero in the counts; the hint says why.
        let coverage = live.unwrap_or_default();

        let hint = if !inference_compiled {
            "binary built without `--features semantic`; rebuild to enable vector search"
                .to_string()
        } else if !weights_installed {
            "weights not installed; run `kungfu embeddings install` (~130MB)".to_string()
        } else if engine_stale {
            "model installed after this session started; restart the session to load it \
             (semantic_search stays keyword-only until then)"
                .to_string()
        } else {
            coverage_hint(
                index_present,
                indexed_vectors,
                live.as_ref().map_err(|e| *e),
            )
        };

        Ok(EmbeddingsStatus {
            ready: inference_compiled
                && weights_installed
                && !engine_stale
                && coverage.embedded > 0,
            model_id: DEFAULT_MODEL_ID.to_string(),
            dim: DEFAULT_DIM,
            inference_compiled,
            weights_installed,
            index_present,
            indexed_vectors,
            indexed_file_vectors,
            indexed_symbols,
            embeddable_symbols: coverage.embeddable,
            embedded_symbols: coverage.embedded,
            stale_vectors: coverage.stale_vectors,
            lagging: index_present && coverage.lagging(),
            models_dir: models_dir.to_string_lossy().to_string(),
            hint,
        })
    }

    /// Build or refresh embeddings for every embeddable symbol. Skips symbols whose
    /// `name+signature+doc` text hash already matches the manifest.
    ///
    /// Requires a real engine (`--features semantic` + installed model). Returns a clear
    /// error otherwise instead of silently doing nothing.
    pub fn embeddings_build(&self) -> Result<EmbeddingsBuildResult> {
        self.ensure_fresh_index()?;
        let mut engine = open_default_engine();
        if !engine.is_real() {
            // One explicit command should yield working vectors: if the binary has
            // inference compiled in but weights are missing, download them now.
            // Without the feature, install_model errors with the rebuild hint.
            kungfu_embed::install_model(&default_models_dir(), DEFAULT_MODEL_ID)?;
            engine = open_default_engine();
        }
        anyhow::ensure!(
            engine.is_real(),
            "no real embedding engine available — check `kungfu embeddings status` (MCP: project_status → embeddings) for the missing step"
        );

        let symbols = self.store.load_symbols()?;
        anyhow::ensure!(
            !symbols.is_empty(),
            "no symbols indexed — run `kungfu index` first"
        );
        let files = self.store.load_files()?;

        let index_dir = self.project.index_dir();
        let mut manifest = EmbeddingManifest::load(&index_dir)?
            .unwrap_or_else(|| EmbeddingManifest::new(engine.model_id(), DEFAULT_DIM));
        anyhow::ensure!(
            manifest.dim == engine.dim(),
            "existing manifest dim {} != engine dim {}; rebuild from scratch",
            manifest.dim,
            engine.dim()
        );

        let texts = embeddable_texts(&symbols, &files);

        let total_known = texts.len();
        let live_ids: std::collections::HashSet<String> =
            texts.iter().map(|(id, _)| id.clone()).collect();
        let pending: Vec<(String, String)> = texts
            .into_iter()
            .filter(|(id, text)| {
                manifest
                    .digests
                    .get(id)
                    .map(|d| *d != text_digest(text))
                    .unwrap_or(true)
            })
            .collect();
        let skipped = total_known - pending.len();

        // Drop vectors for symbols that no longer exist — reindexes change symbol ids
        // (they embed the file content hash), so without pruning the store grows
        // unboundedly and top-K wastes slots on dead ids.
        kungfu_embed::prune_and_compact(&index_dir, &mut manifest, &live_ids)?;

        let embedded = embed_pending(&index_dir, engine.as_ref(), &mut manifest, &pending)?;

        Ok(EmbeddingsBuildResult {
            embedded,
            total_in_store: manifest.offsets.len(),
            skipped_up_to_date: skipped,
        })
    }

    /// Incrementally bring the vector store in line with the current index: prune
    /// vectors for symbols that no longer exist, embed new/changed ones. Designed
    /// for background use after a reindex — it never auto-opts-in (no manifest →
    /// no-op) and never auto-downloads weights; both stay explicit via
    /// `embeddings_build`. The cheap digest diff runs before any model load.
    pub fn embeddings_sync(&self) -> Result<EmbeddingsSyncResult> {
        let index_dir = self.project.index_dir();
        let mut manifest = match EmbeddingManifest::load(&index_dir)? {
            Some(m) => m,
            None => {
                return Ok(EmbeddingsSyncResult {
                    status: "no_store".into(),
                    embedded: 0,
                    pruned: 0,
                    compacted: false,
                })
            }
        };

        let symbols = self.store.load_symbols()?;
        let files = self.store.load_files()?;
        let texts = embeddable_texts(&symbols, &files);
        let live_ids: std::collections::HashSet<String> =
            texts.iter().map(|(id, _)| id.clone()).collect();
        let pending: Vec<(String, String)> = texts
            .into_iter()
            .filter(|(id, text)| {
                manifest
                    .digests
                    .get(id)
                    .map(|d| *d != text_digest(text))
                    .unwrap_or(true)
            })
            .collect();

        let (pruned, compacted) =
            kungfu_embed::prune_and_compact(&index_dir, &mut manifest, &live_ids)?;

        if pending.is_empty() {
            return Ok(EmbeddingsSyncResult {
                status: "up_to_date".into(),
                embedded: 0,
                pruned,
                compacted,
            });
        }

        let engine = open_default_engine();
        if !engine.is_real() {
            return Ok(EmbeddingsSyncResult {
                status: "no_engine".into(),
                embedded: 0,
                pruned,
                compacted,
            });
        }

        let embedded = embed_pending(&index_dir, engine.as_ref(), &mut manifest, &pending)?;
        Ok(EmbeddingsSyncResult {
            status: "synced".into(),
            embedded,
            pruned,
            compacted,
        })
    }
}

/// Embed `pending` (id, text) pairs in batches, appending to the store. The manifest
/// is flushed periodically so a crash mid-build doesn't discard finished batches —
/// `embeddings.bin` is append-only and the manifest is the only row↔symbol link.
fn embed_pending(
    index_dir: &std::path::Path,
    engine: &dyn kungfu_embed::EmbedEngine,
    manifest: &mut EmbeddingManifest,
    pending: &[(String, String)],
) -> Result<usize> {
    let batch_size = 32;
    let flush_every = 16;
    let mut embedded = 0;
    for (batch_idx, chunk) in pending.chunks(batch_size).enumerate() {
        let batch_texts: Vec<&str> = chunk.iter().map(|(_, t)| t.as_str()).collect();
        let vectors = engine.embed_batch(&batch_texts)?;
        for ((id, text), vec) in chunk.iter().zip(vectors.iter()) {
            append_vector(index_dir, manifest, id, text, vec)?;
        }
        embedded += chunk.len();
        if (batch_idx + 1) % flush_every == 0 {
            manifest.save(index_dir)?;
        }
    }
    manifest.save(index_dir)?;
    Ok(embedded)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `VECTOR_IDS` holds one entry for the whole process; every test that reaches
    /// it holds this guard, so a parallel test cannot swap the entry mid-assertion.
    static CACHE_LOCK: Mutex<()> = Mutex::new(());

    fn cache_guard() -> std::sync::MutexGuard<'static, ()> {
        CACHE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ids_of(v: &VectorIds) -> (Vec<&str>, usize) {
        let mut s: Vec<&str> = v.symbols.iter().map(String::as_str).collect();
        s.sort_unstable();
        (s, v.file_vectors)
    }

    #[test]
    fn vector_ids_split_by_kind_and_follow_manifest_rewrites() {
        let _cache = cache_guard();
        let dir = std::env::temp_dir().join(format!("kungfu_vcounts_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(vector_ids(&dir), None, "no manifest → not present");

        let mut m = EmbeddingManifest::new(DEFAULT_MODEL_ID, DEFAULT_DIM);
        m.offsets.insert("s:a".into(), 0);
        m.offsets.insert("f:x".into(), 1);
        m.save(&dir).unwrap();
        let first = vector_ids(&dir).unwrap();
        assert_eq!(ids_of(&first), (vec!["s:a"], 1));
        // Unchanged manifest is served from the stamp cache.
        assert!(Arc::ptr_eq(&first, &vector_ids(&dir).unwrap()));

        m.offsets.insert("s:b".into(), 2);
        m.save(&dir).unwrap();
        assert_eq!(ids_of(&vector_ids(&dir).unwrap()), (vec!["s:a", "s:b"], 1));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Saves a manifest holding exactly `ids` and runs the status decision on it:
    /// the coverage and the store part of the hint, as `embeddings_status` does.
    fn status_on_store(
        tag: &str,
        ids: &[&str],
        symbols: &[kungfu_types::symbol::Symbol],
    ) -> (SymbolCoverage, String) {
        let dir = std::env::temp_dir().join(format!("kungfu_cov_{tag}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let mut m = EmbeddingManifest::new(DEFAULT_MODEL_ID, DEFAULT_DIM);
        for (row, id) in ids.iter().enumerate() {
            m.offsets.insert(id.to_string(), row as u64);
        }
        m.save(&dir).unwrap();
        let _cache = cache_guard();
        let store_ids = vector_ids(&dir);
        let cov = store_coverage(store_ids.as_deref(), symbols);
        let raw = store_ids.as_ref().map_or(0, |v| v.symbols.len());
        let hint = coverage_hint(store_ids.is_some(), raw, Ok(&cov));
        std::fs::remove_dir_all(&dir).ok();
        (cov, hint)
    }

    fn sym(
        id: &str,
        name: &str,
        kind: kungfu_types::symbol::SymbolKind,
        signature: Option<&str>,
        doc: Option<&str>,
    ) -> kungfu_types::symbol::Symbol {
        kungfu_types::symbol::Symbol {
            id: id.to_string(),
            file_id: "f:src/lib.rs".to_string(),
            name: name.to_string(),
            kind,
            language: "rust".to_string(),
            path: "src/lib.rs".to_string(),
            signature: signature.map(String::from),
            span: kungfu_types::symbol::Span {
                start_line: 1,
                end_line: 1,
                start_col: 0,
                end_col: 0,
            },
            parent_symbol_id: None,
            exported: true,
            visibility: None,
            doc_summary: doc.map(String::from),
        }
    }

    /// A type, its bare impl, a documented impl and a method — the shape the Rust
    /// parser emits.
    fn rust_symbols() -> Vec<kungfu_types::symbol::Symbol> {
        use kungfu_types::symbol::SymbolKind;
        vec![
            sym(
                "s:usage",
                "UsageStats",
                SymbolKind::Struct,
                Some("pub struct UsageStats"),
                Some("Per-tool call counters."),
            ),
            sym("s:usage_impl", "UsageStats", SymbolKind::Impl, None, None),
            sym(
                "s:usage_impl_doc",
                "UsageStats",
                SymbolKind::Impl,
                None,
                Some("Persistence helpers."),
            ),
            sym(
                "s:record",
                "record",
                SymbolKind::Method,
                Some("pub fn record(&mut self, tool: &str)"),
                None,
            ),
        ]
    }

    #[test]
    fn bare_impl_blocks_are_not_embedded_but_documented_ones_are() {
        let ids: Vec<String> = embeddable_texts(&rust_symbols(), &[])
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["s:usage", "s:usage_impl_doc", "s:record"]);
    }

    #[test]
    fn non_impl_embed_text_is_unchanged() {
        // Byte-for-byte the pre-filter text, so existing digests stay valid and
        // stores do not re-embed these symbols.
        let texts: std::collections::HashMap<String, String> =
            embeddable_texts(&rust_symbols(), &[]).into_iter().collect();
        assert_eq!(
            texts["s:usage"],
            "UsageStats pub struct UsageStats Per-tool call counters."
        );
        assert_eq!(
            texts["s:record"],
            "record pub fn record(&mut self, tool: &str)"
        );
    }

    #[test]
    fn status_is_ready_when_every_embeddable_symbol_has_a_vector() {
        // Fewer vectors than indexed symbols (the bare impl has none), still complete.
        let (cov, hint) = status_on_store(
            "full",
            &["s:usage", "s:usage_impl_doc", "s:record"],
            &rust_symbols(),
        );
        assert_eq!(
            cov,
            SymbolCoverage {
                embedded: 3,
                embeddable: 3,
                stale_vectors: 0
            }
        );
        assert!(!cov.lagging());
        assert_eq!(hint, "ready — semantic_search will use vector top-K");
    }

    #[test]
    fn status_reports_missing_store_as_not_built() {
        let _cache = cache_guard();
        let dir = std::env::temp_dir().join(format!("kungfu_cov_none_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let ids = vector_ids(&dir);
        assert!(ids.is_none());
        let cov = store_coverage(ids.as_deref(), &rust_symbols());
        assert!(coverage_hint(false, 0, Ok(&cov)).starts_with("vectors not built"));
    }

    /// An unreadable symbol table leaves coverage unknown: its own hint with the
    /// next action, and no row of a present store is called stale.
    #[test]
    fn unreadable_symbol_table_is_not_reported_as_stale_vectors() {
        let hint = coverage_hint(
            true,
            2345,
            Err("index shard /p/.kungfu/index/symbols.json is corrupt"),
        );
        assert_eq!(
            hint,
            "symbol table unreadable (index shard /p/.kungfu/index/symbols.json is \
             corrupt); run `kungfu index` to rebuild it"
        );
    }

    /// No embeddable symbols means `ready` is false (nothing embedded), so the hint
    /// must not say "ready" even though nothing is lagging.
    #[test]
    fn zero_embeddable_symbols_never_read_as_ready() {
        use kungfu_types::symbol::SymbolKind;
        let only_bare_impl = [sym("s:i", "UsageStats", SymbolKind::Impl, None, None)];
        let (cov, hint) = status_on_store("zero", &["s:i", "s:gone"], &only_bare_impl);
        assert_eq!(
            cov,
            SymbolCoverage {
                embedded: 0,
                embeddable: 0,
                stale_vectors: 2
            }
        );
        assert!(!hint.contains("ready"), "{hint}");
        assert_eq!(
            hint,
            "no embeddable symbols in the index; run `kungfu index`; 2 stale vectors \
             (symbols no longer indexed or no longer embedded) are ignored; the next sync \
             or `kungfu embeddings build` prunes them"
        );
    }

    /// A store built before bare impls were skipped, not yet synced: complete,
    /// with the leftover impl row reported as stale rather than as coverage.
    #[test]
    fn older_store_with_impl_vectors_is_complete_and_reports_stale() {
        let (cov, hint) = status_on_store(
            "older",
            &["s:usage", "s:usage_impl", "s:usage_impl_doc", "s:record"],
            &rust_symbols(),
        );
        assert_eq!(
            cov,
            SymbolCoverage {
                embedded: 3,
                embeddable: 3,
                stale_vectors: 1
            }
        );
        assert!(!cov.lagging());
        assert_eq!(
            hint,
            "ready — semantic_search will use vector top-K; 1 stale vectors (symbols no \
             longer indexed or no longer embedded) are ignored; the next sync or \
             `kungfu embeddings build` prunes them"
        );
    }

    /// Regression: stale rows outnumber the gap, so raw rows (4) >= embeddable (3)
    /// would read "in sync" while two symbols have no vector.
    #[test]
    fn stale_vectors_do_not_mask_symbols_without_vectors() {
        let (cov, hint) = status_on_store(
            "masked",
            &["s:usage", "s:usage_impl", "s:gone_a", "s:gone_b"],
            &rust_symbols(),
        );
        assert_eq!(
            cov,
            SymbolCoverage {
                embedded: 1,
                embeddable: 3,
                stale_vectors: 3
            }
        );
        assert!(cov.lagging());
        assert_eq!(
            hint,
            "1/3 embeddable symbols have vectors; rerun `kungfu embeddings build` to catch \
             up; 3 stale vectors (symbols no longer indexed or no longer embedded) are \
             ignored; the next sync or `kungfu embeddings build` prunes them"
        );
    }

    #[test]
    fn stale_impl_vectors_are_pruned_by_the_build_sync_live_set() {
        let dir = std::env::temp_dir().join(format!("kungfu_prune_impl_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let symbols = rust_symbols();
        // An older store embedded every symbol, the bare impl included.
        let mut m = EmbeddingManifest::new("test-model", 2);
        for s in &symbols {
            append_vector(&dir, &mut m, &s.id, &s.id, &[1.0, 0.0]).unwrap();
        }
        // Same live set build and sync compute.
        let live: std::collections::HashSet<String> = embeddable_texts(&symbols, &[])
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let (pruned, _) = kungfu_embed::prune_and_compact(&dir, &mut m, &live).unwrap();
        assert_eq!(pruned, 1);
        assert!(!m.offsets.contains_key("s:usage_impl"));
        assert!(m.offsets.contains_key("s:usage_impl_doc"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
