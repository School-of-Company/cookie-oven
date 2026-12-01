//! Worst-case credit estimate of a chat request, made before it is sent.
//!
//! Input tokens are estimated as one token per `char` (Unicode scalar value), not per byte.
//! Reasons:
//! - The model's tokenizer (Qwen family, byte-level BPE) has whole Hangul syllables and
//!   multi-character ASCII pieces in its vocabulary. English averages about 4 chars per token
//!   and Korean about 1 char per token, so 1 token per char is at or above the real count for
//!   both. Bytes would charge Korean 3x (3 UTF-8 bytes per syllable).
//! - Rare characters (old Hanja, some emoji) can split into 2+ byte tokens. That under-count is
//!   bounded by how rare they are and is covered by the output term below.
//! - Each message adds [`MESSAGE_OVERHEAD_TOKENS`] for chat-template role markers.
//! - Tool definitions are counted by the chars of their JSON.
//! - All input is priced as new (uncached), the higher input price.
//!
//! Output is charged in full at `max_tokens` (thinking is off, and thinking would be billed as
//! output anyway). Output costs 30x input per token, so the output term dominates the estimate
//! and small input errors barely move it. Images cost a flat 30 credits each, exactly.

use llm_client::credits::credits_for;
use llm_client::{ChatRequest, Content, ContentPart, Credits};

pub const MESSAGE_OVERHEAD_TOKENS: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub images: u64,
    pub credits: Credits,
}

/// `max_tokens` must be set; the caller checks that first.
pub fn estimate(req: &ChatRequest, max_tokens: u64) -> Estimate {
    let chars = |s: &str| u64::try_from(s.chars().count()).unwrap_or(u64::MAX);
    let mut input: u64 = 0;
    for m in &req.messages {
        input = input.saturating_add(MESSAGE_OVERHEAD_TOKENS);
        match &m.content {
            Some(Content::Text(t)) => input = input.saturating_add(chars(t)),
            Some(Content::Parts(parts)) => {
                for p in parts {
                    if let ContentPart::Text { text } = p {
                        input = input.saturating_add(chars(text));
                    }
                }
            }
            None => {}
        }
        for call in &m.tool_calls {
            input = input
                .saturating_add(chars(&call.function.name))
                .saturating_add(chars(&call.function.arguments));
        }
    }
    for tool in &req.tools {
        let json = serde_json::to_string(tool).unwrap_or_default();
        input = input.saturating_add(chars(&json));
    }
    let images = req.image_count();
    Estimate {
        input_tokens: input,
        output_tokens: max_tokens,
        images,
        credits: credits_for(input, 0, max_tokens, images),
    }
}

#[cfg(test)]
mod tests {
    use llm_client::Message;

    use super::*;

    #[test]
    fn counts_chars_not_bytes_and_charges_full_output() {
        // "안녕하세요" is 5 chars, 15 bytes.
        let req = ChatRequest::new(vec![Message::user("안녕하세요")]);
        let e = estimate(&req, 100);
        assert_eq!(e.input_tokens, MESSAGE_OVERHEAD_TOKENS + 5);
        assert_eq!(e.output_tokens, 100);
        assert_eq!(
            e.credits,
            credits_for(MESSAGE_OVERHEAD_TOKENS + 5, 0, 100, 0)
        );
    }

    #[test]
    fn images_are_counted_flat() {
        let req = ChatRequest::new(vec![Message::user_parts(vec![
            ContentPart::text("ab"),
            ContentPart::image_data_url("data:image/png;base64,AAAA"),
        ])]);
        let e = estimate(&req, 0);
        assert_eq!((e.input_tokens, e.images), (MESSAGE_OVERHEAD_TOKENS + 2, 1));
    }
}
