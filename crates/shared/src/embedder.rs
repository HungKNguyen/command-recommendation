use thiserror::Error;

#[derive(Debug, Error)]
pub enum EmbedderError {
    #[error("embedding failed: {0}")]
    Embedding(String),
    #[error("model loading failed: {0}")]
    ModelLoad(String),
}

/// Trait for generating text embeddings.
pub trait Embedder: Send + Sync {
    /// Generate an L2-normalized embedding vector for the given text.
    fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedderError>;
    /// The dimensionality of the embedding vectors.
    fn dimension(&self) -> usize;
}

// ---------------------------------------------------------------------------
// Neural embedder: sentence-transformers/all-MiniLM-L6-v2 via candle
// ---------------------------------------------------------------------------
#[cfg(feature = "neural-embeddings")]
mod neural {
    use super::{Embedder, EmbedderError};

    use candle_core::{Device, Tensor};
    use candle_nn::VarBuilder;
    use candle_transformers::models::bert::{BertModel, Config, DTYPE};
    use hf_hub::{api::sync::Api, Repo, RepoType};
    use tokenizers::Tokenizer;

    /// Embedding dimension for all-MiniLM-L6-v2.
    pub const EMBEDDING_DIM: usize = 384;

    const MODEL_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";
    const REVISION: &str = "main";

    /// Sentence embedder using all-MiniLM-L6-v2 via candle.
    ///
    /// Initialize once at startup (~1-3s), then ~5-15ms per embed call.
    /// Model weights (~91MB) are downloaded on first use and cached in
    /// `~/.cache/huggingface/hub/`.
    pub struct SentenceEmbedder {
        model: BertModel,
        tokenizer: Tokenizer,
        device: Device,
    }

    impl SentenceEmbedder {
        /// Initialize the embedder. Downloads model on first call (~91MB).
        pub fn new() -> Result<Self, EmbedderError> {
            let device = Device::Cpu;

            let repo = Repo::with_revision(
                MODEL_ID.to_string(),
                RepoType::Model,
                REVISION.to_string(),
            );
            let api = Api::new()
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to init HF API: {e}")))?;
            let api = api.repo(repo);

            let config_path = api
                .get("config.json")
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to get config.json: {e}")))?;
            let tokenizer_path = api
                .get("tokenizer.json")
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to get tokenizer.json: {e}")))?;
            let weights_path = api
                .get("model.safetensors")
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to get model.safetensors: {e}")))?;

            let config_str = std::fs::read_to_string(&config_path)
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to read config: {e}")))?;
            let config: Config = serde_json::from_str(&config_str)
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to parse config: {e}")))?;

            let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to load tokenizer: {e}")))?;
            tokenizer.with_padding(None);
            let _ = tokenizer.with_truncation(None);

            let vb = unsafe {
                VarBuilder::from_mmaped_safetensors(&[weights_path], DTYPE, &device)
                    .map_err(|e| EmbedderError::ModelLoad(format!("failed to load weights: {e}")))?
            };
            let model = BertModel::load(vb, &config)
                .map_err(|e| EmbedderError::ModelLoad(format!("failed to build model: {e}")))?;

            tracing::info!("Loaded sentence-transformers/all-MiniLM-L6-v2 (384-dim)");

            Ok(Self {
                model,
                tokenizer,
                device,
            })
        }
    }

    impl Embedder for SentenceEmbedder {
        fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedderError> {
            let map_err = |e: candle_core::Error| EmbedderError::Embedding(e.to_string());

            let encoding = self.tokenizer
                .encode(text, true)
                .map_err(|e| EmbedderError::Embedding(format!("tokenization failed: {e}")))?;

            let token_ids = encoding.get_ids().to_vec();
            let attention_mask = encoding.get_attention_mask().to_vec();

            let token_ids = Tensor::new(&token_ids[..], &self.device)
                .map_err(map_err)?
                .unsqueeze(0)
                .map_err(map_err)?;
            let attention_mask_tensor = Tensor::new(&attention_mask[..], &self.device)
                .map_err(map_err)?
                .unsqueeze(0)
                .map_err(map_err)?;
            let token_type_ids = token_ids.zeros_like().map_err(map_err)?;

            // Forward pass
            let embeddings = self
                .model
                .forward(&token_ids, &token_type_ids, Some(&attention_mask_tensor))
                .map_err(map_err)?;

            // Masked mean pooling
            let attention_mask_f = attention_mask_tensor
                .to_dtype(DTYPE)
                .map_err(map_err)?
                .unsqueeze(2)
                .map_err(map_err)?;
            let sum_mask = attention_mask_f.sum(1).map_err(map_err)?;
            let pooled = embeddings
                .broadcast_mul(&attention_mask_f)
                .map_err(map_err)?
                .sum(1)
                .map_err(map_err)?
                .broadcast_div(&sum_mask)
                .map_err(map_err)?;

            // L2 normalization
            let norm = pooled
                .sqr()
                .map_err(map_err)?
                .sum_keepdim(1)
                .map_err(map_err)?
                .sqrt()
                .map_err(map_err)?;
            let normalized = pooled.broadcast_div(&norm).map_err(map_err)?;

            let result: Vec<f32> = normalized.squeeze(0).map_err(map_err)?.to_vec1().map_err(map_err)?;
            Ok(result)
        }

        fn dimension(&self) -> usize {
            EMBEDDING_DIM
        }
    }
}

#[cfg(feature = "neural-embeddings")]
pub use neural::{SentenceEmbedder, EMBEDDING_DIM};

#[cfg(test)]
#[cfg(feature = "neural-embeddings")]
mod tests {
    use super::*;

    // Note: these tests require model download (~91MB) on first run.
    // They are only compiled with --features neural-embeddings.

    #[test]
    fn test_sentence_embedder_loads() {
        let embedder = SentenceEmbedder::new().expect("model should load");
        assert_eq!(embedder.dimension(), 384);
    }

    #[test]
    fn test_embed_returns_correct_dimension() {
        let embedder = SentenceEmbedder::new().unwrap();
        let embedding = embedder.embed("cargo build").unwrap();
        assert_eq!(embedding.len(), 384);
    }

    #[test]
    fn test_embed_is_normalized() {
        let embedder = SentenceEmbedder::new().unwrap();
        let embedding = embedder.embed("cargo build --release").unwrap();
        let magnitude: f32 = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (magnitude - 1.0).abs() < 1e-4,
            "magnitude = {magnitude}"
        );
    }

    #[test]
    fn test_similar_commands_closer() {
        let embedder = SentenceEmbedder::new().unwrap();
        let a = embedder.embed("cargo build").unwrap();
        let b = embedder.embed("cargo build --release").unwrap();
        let c = embedder.embed("git push origin main").unwrap();

        let sim_ab: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let sim_ac: f32 = a.iter().zip(c.iter()).map(|(x, y)| x * y).sum();

        assert!(
            sim_ab > sim_ac,
            "Expected 'cargo build' closer to 'cargo build --release' than to 'git push' (ab={sim_ab}, ac={sim_ac})"
        );
    }

    /// Compare our Rust embeddings against Python sentence-transformers reference output.
    /// Reference generated via:
    ///   model = SentenceTransformer("sentence-transformers/all-MiniLM-L6-v2")
    ///   model.encode(text, normalize_embeddings=True)
    #[test]
    fn test_matches_python_reference() {
        let reference_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap().parent().unwrap()
            .join("tests/reference_embeddings.json");

        let reference_json = std::fs::read_to_string(&reference_path)
            .expect("reference_embeddings.json not found — run the Python script first");
        let reference: std::collections::HashMap<String, Vec<f64>> =
            serde_json::from_str(&reference_json).unwrap();

        let embedder = SentenceEmbedder::new().unwrap();

        for (text, python_emb) in &reference {
            let rust_emb = embedder.embed(text).unwrap();
            assert_eq!(rust_emb.len(), python_emb.len(), "dimension mismatch for '{text}'");

            // Cosine similarity (both are L2-normalized, so dot product = cosine sim)
            let cosine_sim: f64 = rust_emb.iter()
                .zip(python_emb.iter())
                .map(|(r, p)| *r as f64 * p)
                .sum();

            // Max absolute element-wise difference
            let max_diff: f64 = rust_emb.iter()
                .zip(python_emb.iter())
                .map(|(r, p)| (*r as f64 - p).abs())
                .fold(0.0_f64, f64::max);

            // Mean absolute difference
            let mean_diff: f64 = rust_emb.iter()
                .zip(python_emb.iter())
                .map(|(r, p)| (*r as f64 - p).abs())
                .sum::<f64>() / rust_emb.len() as f64;

            println!("{text:35}  cosine={cosine_sim:.6}  max_diff={max_diff:.6}  mean_diff={mean_diff:.8}");

            assert!(
                cosine_sim > 0.99,
                "Cosine similarity too low for '{text}': {cosine_sim:.6} (expected > 0.99)"
            );
            assert!(
                max_diff < 0.05,
                "Max element diff too large for '{text}': {max_diff:.6} (expected < 0.05)"
            );
        }
    }
}
