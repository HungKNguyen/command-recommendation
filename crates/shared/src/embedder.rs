use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Dimension of the embedding vectors.
pub const EMBEDDING_DIM: usize = 128;

/// Generate an embedding vector for the given text using feature hashing.
///
/// This is a lightweight, deterministic embedding that maps character trigrams
/// to a fixed-size vector using the hashing trick. Commands with similar text
/// will produce similar vectors, enabling approximate semantic matching via
/// cosine similarity.
///
/// This can be replaced with a neural sentence-transformer model (e.g., via
/// candle) for higher-quality embeddings in the future.
pub fn embed_text(text: &str) -> Vec<f64> {
    let mut vector = vec![0.0_f64; EMBEDDING_DIM];

    let normalized = text.to_lowercase();
    let chars: Vec<char> = normalized.chars().collect();

    if chars.is_empty() {
        return vector; // Zero vector for empty text
    }

    if chars.len() < 3 {
        // For very short text, hash the whole string
        let mut hasher = DefaultHasher::new();
        normalized.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % EMBEDDING_DIM;
        vector[idx] = 1.0;
        return l2_normalize(vector);
    }

    // Character trigram feature hashing
    for window in chars.windows(3) {
        let trigram: String = window.iter().collect();
        let mut hasher = DefaultHasher::new();
        trigram.hash(&mut hasher);
        let hash = hasher.finish();
        let idx = (hash as usize) % EMBEDDING_DIM;
        // Use sign bit for sign hashing (reduces collision effects)
        let sign = if (hash >> 63) == 0 { 1.0 } else { -1.0 };
        vector[idx] += sign;
    }

    // Also add word-level unigram features for better discrimination
    for word in normalized.split_whitespace() {
        let mut hasher = DefaultHasher::new();
        word.hash(&mut hasher);
        let hash = hasher.finish();
        let idx = (hash as usize) % EMBEDDING_DIM;
        let sign = if (hash >> 63) == 0 { 1.0 } else { -1.0 };
        vector[idx] += sign * 2.0; // Higher weight for whole words
    }

    l2_normalize(vector)
}

/// L2-normalize a vector so its magnitude is 1.0 (unit vector).
fn l2_normalize(mut vector: Vec<f64>) -> Vec<f64> {
    let magnitude: f64 = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if magnitude > 0.0 {
        for v in vector.iter_mut() {
            *v /= magnitude;
        }
    }
    vector
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embed_text_returns_correct_dimension() {
        let embedding = embed_text("cargo build");
        assert_eq!(embedding.len(), EMBEDDING_DIM);
    }

    #[test]
    fn test_embed_text_is_normalized() {
        let embedding = embed_text("cargo build --release");
        let magnitude: f64 = embedding.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((magnitude - 1.0).abs() < 1e-10, "magnitude = {magnitude}");
    }

    #[test]
    fn test_embed_text_is_deterministic() {
        let a = embed_text("git push origin main");
        let b = embed_text("git push origin main");
        assert_eq!(a, b);
    }

    #[test]
    fn test_similar_commands_have_higher_similarity() {
        let a = embed_text("cargo build");
        let b = embed_text("cargo build --release");
        let c = embed_text("git push origin main");

        let sim_ab: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let sim_ac: f64 = a.iter().zip(c.iter()).map(|(x, y)| x * y).sum();

        assert!(
            sim_ab > sim_ac,
            "Expected 'cargo build' closer to 'cargo build --release' than to 'git push origin main' (sim_ab={sim_ab}, sim_ac={sim_ac})"
        );
    }

    #[test]
    fn test_embed_short_text() {
        let embedding = embed_text("ls");
        assert_eq!(embedding.len(), EMBEDDING_DIM);
        let magnitude: f64 = embedding.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((magnitude - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_embed_empty_text() {
        let embedding = embed_text("");
        assert_eq!(embedding.len(), EMBEDDING_DIM);
        // Empty string has no trigrams and no words, so vector is all zeros
        // After normalization of zero vector, it stays zero
        let magnitude: f64 = embedding.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!(magnitude < 1e-10);
    }
}
