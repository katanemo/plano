use log::debug;

fn bare_model_name(model_name: &str) -> &str {
    model_name
        .rsplit_once('/')
        .map(|(_, bare)| bare)
        .unwrap_or(model_name)
}

/// Returns `true` when `model_name` maps to a known OpenAI BPE tokenizer rather
/// than falling back to the generic `gpt-4o` estimator.
pub fn has_dedicated_tokenizer(model_name: &str) -> bool {
    let bare = bare_model_name(model_name);
    bare.starts_with("gpt-4")
        || bare.starts_with("gpt-3.5")
        || bare.starts_with("gpt-5")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
}

#[allow(dead_code)]
pub fn token_count(model_name: &str, text: &str) -> Result<usize, String> {
    debug!("TOKENIZER: computing token count for model={}", model_name);
    //HACK: add support for tokenizing mistral and other models
    //filed issue https://github.com/katanemo/arch/issues/222

    let bare = bare_model_name(model_name);
    let updated_model = if bare.starts_with("gpt-4o")
        || bare.starts_with("gpt-4.1")
        || bare.starts_with("gpt-5")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
    {
        "gpt-4o"
    } else if bare.starts_with("gpt-4") || bare.starts_with("gpt-3.5") {
        bare
    } else {
        debug!(
            "tiktoken_rs: unsupported model: {}, using gpt-4o to compute token count",
            model_name
        );
        "gpt-4o"
    };

    // Consideration: is it more expensive to instantiate the BPE object every time, or to contend the singleton?
    let bpe = tiktoken_rs::get_bpe_from_model(updated_model).map_err(|e| e.to_string())?;
    Ok(bpe.encode_ordinary(text).len())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn encode_ordinary() {
        let model_name = "gpt-3.5-turbo";
        let text = "How many tokens does this sentence have?";
        assert_eq!(
            8,
            token_count(model_name, text).expect("correct tokenization")
        );
    }

    #[test]
    fn distinguishes_provider_prefixed_tokenizers() {
        assert!(has_dedicated_tokenizer("openai/gpt-4"));
        assert!(has_dedicated_tokenizer("openai/gpt-4o"));
        assert!(has_dedicated_tokenizer("openai/o3"));
        assert!(!has_dedicated_tokenizer("anthropic/claude-sonnet-4-5"));

        // Verify provider-prefixed model names resolve identically to bare names and
        // cl100k_base (gpt-4) differs from o200k_base (gpt-4o) on non-English / numeric text.
        let sample = "你好世界こんにちは 한국어 테스트 1234567890\n".repeat(20);
        assert_eq!(
            token_count("openai/gpt-4", &sample).unwrap(),
            token_count("gpt-4", &sample).unwrap()
        );
        assert_eq!(
            token_count("openai/gpt-4o", &sample).unwrap(),
            token_count("gpt-4o", &sample).unwrap()
        );
        assert_ne!(
            token_count("openai/gpt-4", &sample).unwrap(),
            token_count("openai/gpt-4o", &sample).unwrap()
        );
    }
}
