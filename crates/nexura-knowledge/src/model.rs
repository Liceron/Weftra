//! Data model: documents, index lineage and generations, citations and search hits.

use nexura_core::canonical::sha256_hex;
use nexura_core::{DistanceMetric, NexuraError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::chunk::PageSpan;

/// Seconds since the Unix epoch.
pub fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Binds the chunker configuration and embedding model to an index, so any change yields a
/// distinct lineage (`lin_<16 hex>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexLineage {
    /// Chunker strategy name.
    pub chunker_name: String,
    /// Hash of the chunker configuration.
    pub chunker_config_hash: String,
    /// Embedding model id.
    pub model_name: String,
    /// Embedding model revision label.
    pub model_revision: String,
    /// Embedding dimensions.
    pub dimensions: usize,
    /// Derived id `lin_<first 16 hex of sha256(chunker:hash:model:revision:dims)>`.
    pub lineage_id: String,
    /// Creation time (seconds).
    pub created_at: f64,
    /// Free-form extras.
    #[serde(default)]
    pub extra: Map<String, Value>,
}

impl IndexLineage {
    /// Build a lineage and derive its id.
    pub fn new(chunker_name: &str, chunker_config_hash: &str, model_name: &str, model_revision: &str, dimensions: usize) -> Self {
        let raw = format!("{chunker_name}:{chunker_config_hash}:{model_name}:{model_revision}:{dimensions}");
        Self {
            chunker_name: chunker_name.into(),
            chunker_config_hash: chunker_config_hash.into(),
            model_name: model_name.into(),
            model_revision: model_revision.into(),
            dimensions,
            lineage_id: format!("lin_{}", &sha256_hex(raw.as_bytes())[..16]),
            created_at: now_secs(),
            extra: Map::new(),
        }
    }

    /// Vectors of the two lineages can be compared (same model, revision and dimensions).
    pub fn is_compatible_with(&self, other: &IndexLineage) -> bool {
        self.dimensions == other.dimensions && self.model_name == other.model_name && self.model_revision == other.model_revision
    }
}

/// Lifecycle of an [`IndexGeneration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationStatus {
    /// Being filled; never searched.
    Building,
    /// Serving searches (at most one per collection).
    Active,
    /// Replaced by a newer generation; data may still exist.
    Retired,
    /// Data deleted.
    Dropped,
}

/// One immutable-once-active build of a collection's index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexGeneration {
    /// `gen_<n>_<lineage_id[..8]>`.
    pub generation_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Workspace id.
    pub workspace_id: String,
    /// What the index was built with.
    pub lineage: IndexLineage,
    /// Embedding dimensions.
    pub dimensions: usize,
    /// Similarity metric.
    pub metric: DistanceMetric,
    /// Lifecycle state.
    pub status: GenerationStatus,
    /// Chunks stored.
    pub record_count: usize,
    /// Creation time.
    pub created_at: f64,
    /// Activation time, once active.
    pub activated_at: Option<f64>,
}

/// Tracks the generations of one collection. `activate` is the atomic switch: under `&mut self`
/// the previous active generation becomes `Retired` and the new one `Active` together, so a
/// reader holding the catalog never observes zero or two active generations.
#[derive(Debug, Clone, Default)]
pub struct GenerationCatalog {
    generations: Vec<IndexGeneration>,
}

impl GenerationCatalog {
    /// Empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a `Building` generation. Ids are `gen_<count+1>_<lineage_id[..8]>`.
    pub fn create_generation(&mut self, workspace_id: &str, collection_id: &str, lineage: IndexLineage, metric: DistanceMetric) -> Result<IndexGeneration> {
        if lineage.dimensions == 0 {
            return Err(NexuraError::DimensionMismatch { expected: 1, actual: 0 });
        }
        let id = format!("gen_{}_{}", self.generations.len() + 1, &lineage.lineage_id[..8]);
        let generation = IndexGeneration {
            generation_id: id,
            collection_id: collection_id.into(),
            workspace_id: workspace_id.into(),
            dimensions: lineage.dimensions,
            lineage,
            metric,
            status: GenerationStatus::Building,
            record_count: 0,
            created_at: now_secs(),
            activated_at: None,
        };
        self.generations.push(generation.clone());
        Ok(generation)
    }

    /// Atomically make a `Building` generation active and retire the previous one. Returns the
    /// retired generation, if any.
    pub fn activate(&mut self, generation_id: &str) -> Result<Option<IndexGeneration>> {
        let pos = self
            .generations
            .iter()
            .position(|g| g.generation_id == generation_id)
            .ok_or_else(|| NexuraError::NotFound(format!("GENERATION_NOT_FOUND: {generation_id}")))?;
        if self.generations[pos].status != GenerationStatus::Building {
            return Err(NexuraError::Conflict(format!(
                "IMMUTABLE_GENERATION: generation {generation_id} is {:?}, only building generations can be activated",
                self.generations[pos].status
            )));
        }
        let mut retired = None;
        for (i, g) in self.generations.iter_mut().enumerate() {
            if i != pos && g.status == GenerationStatus::Active {
                g.status = GenerationStatus::Retired;
                retired = Some(g.clone());
            }
        }
        let g = &mut self.generations[pos];
        g.status = GenerationStatus::Active;
        g.activated_at = Some(now_secs());
        Ok(retired)
    }

    /// Mark a non-active generation `Dropped` (its data has been deleted).
    pub fn drop_generation(&mut self, generation_id: &str) -> Result<()> {
        let g = self
            .generations
            .iter_mut()
            .find(|g| g.generation_id == generation_id)
            .ok_or_else(|| NexuraError::NotFound(format!("GENERATION_NOT_FOUND: {generation_id}")))?;
        if g.status == GenerationStatus::Active {
            return Err(NexuraError::Conflict("IMMUTABLE_GENERATION: the active generation cannot be dropped".into()));
        }
        g.status = GenerationStatus::Dropped;
        Ok(())
    }

    /// Set a generation's chunk count.
    pub fn set_record_count(&mut self, generation_id: &str, count: usize) {
        if let Some(g) = self.generations.iter_mut().find(|g| g.generation_id == generation_id) {
            g.record_count = count;
        }
    }

    /// The generation serving searches.
    pub fn active(&self) -> Option<&IndexGeneration> {
        self.generations.iter().find(|g| g.status == GenerationStatus::Active)
    }

    /// Look up by id.
    pub fn get(&self, generation_id: &str) -> Option<&IndexGeneration> {
        self.generations.iter().find(|g| g.generation_id == generation_id)
    }

    /// All generations, oldest first.
    pub fn all(&self) -> &[IndexGeneration] {
        &self.generations
    }
}

/// A named collection of documents inside a workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Collection {
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Display name.
    pub name: String,
    /// Description.
    pub description: Option<String>,
    /// Creation time.
    pub created_at: f64,
}

/// A stored document with lineage information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeDocument {
    /// `doc_<12 hex>`; kept when a same-title upload replaces the document.
    pub document_id: String,
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Title (unique per collection).
    pub title: String,
    /// Where the document came from.
    pub source_uri: Option<String>,
    /// MIME type.
    pub mime_type: String,
    /// SHA-256 hex of the text bytes (version fingerprint).
    pub content_hash: String,
    /// Text size in bytes.
    pub byte_size: usize,
    /// Full text.
    pub text: String,
    /// Number of chunks in the active generation.
    pub chunk_count: usize,
    /// `indexed`.
    pub status: String,
    /// Starts at 1, incremented every time the content is replaced.
    pub version: u32,
    /// Creation time (kept on replace).
    pub created_at: f64,
    /// Last update time.
    pub updated_at: f64,
    /// Caller metadata.
    #[serde(default)]
    pub metadata: Map<String, Value>,
    /// Page spans (code points) when the parser knew pages; empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<PageSpan>,
}

/// What an ingest call did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestOutcome {
    /// The resulting document.
    pub document: KnowledgeDocument,
    /// Identical content already present: nothing was re-indexed.
    pub deduplicated: bool,
    /// A same-title document with different content was replaced.
    pub replaced: bool,
    /// Duplicate content, but source URI or metadata changed and was applied.
    pub metadata_updated: bool,
}

/// Verifiable pointer from a search hit to its source chunk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Citation {
    /// `[n]`, 1-based position in the result list.
    pub citation_id: String,
    /// Document id.
    pub document_id: String,
    /// Document title.
    pub title: String,
    /// Chunk position in the document.
    pub chunk_index: usize,
    /// Chunk id.
    pub chunk_id: String,
    /// Start offset in the document text (code points).
    pub start_char: usize,
    /// End offset (code points, exclusive).
    pub end_char: usize,
    /// Source URI.
    pub source_uri: Option<String>,
    /// First page, only when the parser knew pages.
    pub page_start: Option<u32>,
    /// Last page.
    pub page_end: Option<u32>,
}

/// One ranked search result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Chunk id.
    pub chunk_id: String,
    /// Document id.
    pub document_id: String,
    /// Document title.
    pub title: String,
    /// Chunk position.
    pub chunk_index: usize,
    /// Chunk text.
    pub text: String,
    /// At most 500 chars centred on the first highlight.
    pub snippet: String,
    /// Highlight spans in the snippet, UTF-16 code units.
    pub highlights: Vec<(usize, usize)>,
    /// Highlight spans in the snippet, code points.
    pub highlights_cp: Vec<(usize, usize)>,
    /// Fused RRF score normalised to `0..=1`.
    pub score: f64,
    /// 1-based rank in the vector ranking.
    pub vector_rank: Option<usize>,
    /// 1-based rank in the keyword ranking.
    pub keyword_rank: Option<usize>,
    /// Cosine (or store) similarity of the vector ranking.
    pub vector_score: Option<f64>,
    /// `vector` and/or `keyword`.
    pub matched_by: Vec<String>,
    /// Chunk metadata (headings, caller metadata under `metadata`).
    #[serde(default)]
    pub metadata: Map<String, Value>,
    /// Citation for this hit.
    pub citation: Citation,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lineage(model: &str) -> IndexLineage {
        IndexLineage::new("fixed_window", "abcd1234abcd1234", model, "v1", 8)
    }

    #[test]
    fn lineage_id_is_stable_and_sensitive() {
        let a = lineage("m1");
        assert_eq!(a.lineage_id, lineage("m1").lineage_id);
        assert_ne!(a.lineage_id, lineage("m2").lineage_id);
        assert!(a.lineage_id.starts_with("lin_") && a.lineage_id.len() == 20);
        assert!(a.is_compatible_with(&lineage("m1")));
        assert!(!a.is_compatible_with(&lineage("m2")));
    }

    #[test]
    fn generation_ids_and_atomic_switch() {
        let mut cat = GenerationCatalog::new();
        let g1 = cat.create_generation("w", "c", lineage("m1"), DistanceMetric::Cosine).unwrap();
        assert_eq!(g1.generation_id, format!("gen_1_{}", &g1.lineage.lineage_id[..8]));
        assert_eq!(g1.status, GenerationStatus::Building);
        assert!(cat.active().is_none());
        assert!(cat.activate(&g1.generation_id).unwrap().is_none());
        assert_eq!(cat.active().unwrap().generation_id, g1.generation_id);

        let g2 = cat.create_generation("w", "c", lineage("m2"), DistanceMetric::Cosine).unwrap();
        assert!(g2.generation_id.starts_with("gen_2_"));
        // building generation does not disturb the active one
        assert_eq!(cat.active().unwrap().generation_id, g1.generation_id);
        let retired = cat.activate(&g2.generation_id).unwrap().unwrap();
        assert_eq!(retired.generation_id, g1.generation_id);
        let actives = cat.all().iter().filter(|g| g.status == GenerationStatus::Active).count();
        assert_eq!(actives, 1);
        assert_eq!(cat.get(&g1.generation_id).unwrap().status, GenerationStatus::Retired);
        assert!(cat.get(&g2.generation_id).unwrap().activated_at.is_some());

        // retired / active generations are immutable for activation
        assert!(cat.activate(&g1.generation_id).is_err());
        assert!(cat.activate(&g2.generation_id).is_err());
        assert!(cat.activate("nope").is_err());
        // active cannot be dropped, retired can
        assert!(cat.drop_generation(&g2.generation_id).is_err());
        cat.drop_generation(&g1.generation_id).unwrap();
        assert_eq!(cat.get(&g1.generation_id).unwrap().status, GenerationStatus::Dropped);
        // failed activation left the world untouched
        assert_eq!(cat.active().unwrap().generation_id, g2.generation_id);
    }

    #[test]
    fn zero_dimensions_rejected() {
        let mut cat = GenerationCatalog::new();
        let mut l = lineage("m");
        l.dimensions = 0;
        assert!(matches!(cat.create_generation("w", "c", l, DistanceMetric::Cosine), Err(NexuraError::DimensionMismatch { expected: 1, actual: 0 })));
    }
}
