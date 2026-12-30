//! The one token estimator the cost reports use.

/// ASCII is ~4 characters per token; a wide (non-ASCII) character is its own token. Dividing CJK by
/// 4 would under-price a payload with Chinese text in it.
pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut wide = 0usize;
    for ch in text.chars() {
        if (ch as u32) < 128 {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(4) + wide
}
