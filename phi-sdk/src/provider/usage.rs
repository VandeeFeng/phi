use super::ProviderApi;
use crate::models::{InputTokenAccounting, ModelCost};
use rig::completion::{CompletionResponse, Usage};

pub(crate) use crate::transcript::UsageObservation as ObservedUsage;

impl From<Usage> for ObservedUsage {
    fn from(usage: Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cache_read_tokens: usage.cached_input_tokens,
            cache_write_tokens: usage.cache_creation_input_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }
}

impl From<&Usage> for ObservedUsage {
    fn from(usage: &Usage) -> Self {
        Self::from(*usage)
    }
}

pub(crate) fn input_accounting(api: ProviderApi) -> InputTokenAccounting {
    match api {
        ProviderApi::AnthropicMessages => InputTokenAccounting::ExcludesCache,
        _ => InputTokenAccounting::IncludesCache,
    }
}

impl ObservedUsage {
    pub(crate) fn context_tokens(&self, api: ProviderApi) -> Option<(u64, u64)> {
        let mut input = self.input_tokens?;
        if matches!(input_accounting(api), InputTokenAccounting::ExcludesCache) {
            input = input
                .checked_add(self.cache_read_tokens?)?
                .checked_add(self.cache_write_tokens?)?;
        }
        let mut output = self.output_tokens?;
        if api == ProviderApi::GeminiGenerateContent {
            output = output.checked_add(self.reasoning_tokens?)?;
        }
        Some((input, output))
    }

    pub(crate) fn output_for_cost(&self, api: ProviderApi, output: u64) -> u64 {
        match api {
            ProviderApi::GeminiGenerateContent => {
                output.saturating_add(self.reasoning_tokens.unwrap_or_default())
            }
            _ => output,
        }
    }

    pub(crate) fn estimated_cost(&self, api: ProviderApi, rates: &ModelCost) -> Option<f64> {
        let (input, output, cache_read, cache_write) = (
            self.input_tokens?,
            self.output_tokens?,
            self.cache_read_tokens?,
            self.cache_write_tokens?,
        );
        if api == ProviderApi::GeminiGenerateContent {
            self.reasoning_tokens?;
        }
        let output = self.output_for_cost(api, output);
        let counts = [input, output, cache_read, cache_write];
        let known_rates = std::iter::once([
            rates.input,
            rates.output,
            rates.cache_read,
            rates.cache_write,
        ])
        .chain(
            rates
                .tiers
                .iter()
                .map(|tier| [tier.input, tier.output, tier.cache_read, tier.cache_write]),
        )
        .all(|rates| {
            counts
                .iter()
                .zip(rates)
                .all(|(count, rate)| rate.is_finite() && rate >= 0.0 && (*count == 0 || rate > 0.0))
        });
        if !known_rates {
            return None;
        }
        let cost = crate::models::estimate_usage_cost(
            input_accounting(api),
            rates,
            input,
            output,
            cache_read,
            cache_write,
        );
        (cost.is_finite() && cost >= 0.0).then_some(cost)
    }
}

pub(crate) fn observe_usage(
    response: &CompletionResponse,
    api: ProviderApi,
    raw_limit: usize,
) -> ObservedUsage {
    let mut observed = ObservedUsage::from(response.usage);
    // Phi's persisted accounting predates Rig's inclusive normalized counters.
    if api == ProviderApi::AnthropicMessages {
        observed.input_tokens = observed.input_tokens.and_then(|input| {
            input
                .checked_sub(observed.cache_read_tokens?)?
                .checked_sub(observed.cache_write_tokens?)
        });
    }
    if api == ProviderApi::GeminiGenerateContent {
        observed.output_tokens = observed
            .output_tokens
            .and_then(|output| output.checked_sub(observed.reasoning_tokens?));
    }
    if matches!(
        api,
        ProviderApi::OpenAiCompletions | ProviderApi::DeepSeekChat
    ) && let Some(usage) = response.raw.get("usage").filter(|usage| usage.is_object())
    {
        // Rig can infer output from total; inferred counts are not provider observations.
        observed.output_tokens = usage
            .get("completion_tokens")
            .and_then(serde_json::Value::as_u64);
    }
    if super::generation::serialized_size(&response.raw, raw_limit).is_ok() {
        match api {
            ProviderApi::AnthropicMessages => {
                observed.input_tokens = response
                    .raw
                    .pointer("/usage/input_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .or(observed.input_tokens);
            }
            ProviderApi::GeminiGenerateContent => {
                observed.output_tokens = response
                    .raw
                    .pointer("/usageMetadata/candidatesTokenCount")
                    .and_then(serde_json::Value::as_u64)
                    .or(observed.output_tokens);
            }
            _ => {}
        }
    }
    observed
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn response() -> CompletionResponse {
        CompletionResponse::new(
            Vec::new(),
            Usage::default(),
            rig::message::Origin::new("test", "test", "test"),
            serde_json::Value::Null,
        )
    }

    #[test]
    fn normalized_counters_preserve_phi_accounting() {
        let mut response = response();
        response.usage = Usage::new()
            .input_tokens(100)
            .output_tokens(30)
            .cached_input_tokens(20)
            .cache_creation_input_tokens(10)
            .reasoning_tokens(5);
        let anthropic = observe_usage(&response, ProviderApi::AnthropicMessages, 0);
        assert_eq!(anthropic.input_tokens, Some(70));
        assert_eq!(anthropic.output_tokens, Some(30));
        assert_eq!(
            anthropic.context_tokens(ProviderApi::AnthropicMessages),
            Some((100, 30))
        );
        let gemini = observe_usage(&response, ProviderApi::GeminiGenerateContent, 0);
        assert_eq!(gemini.input_tokens, Some(100));
        assert_eq!(gemini.output_tokens, Some(25));
        assert_eq!(
            gemini.context_tokens(ProviderApi::GeminiGenerateContent),
            Some((100, 30))
        );
        assert_eq!(
            gemini.output_for_cost(ProviderApi::GeminiGenerateContent, 25),
            30
        );
    }

    #[test]
    fn bounded_native_counts_preserve_known_usage() {
        for (api, raw) in [
            (
                ProviderApi::AnthropicMessages,
                serde_json::json!({"usage": {"input_tokens": 0}}),
            ),
            (
                ProviderApi::GeminiGenerateContent,
                serde_json::json!({"usageMetadata": {"candidatesTokenCount": 0}}),
            ),
        ] {
            let mut response = response();
            response.raw = raw;
            let observed = observe_usage(&response, api, 4096);
            match api {
                ProviderApi::AnthropicMessages => assert_eq!(observed.input_tokens, Some(0)),
                _ => assert_eq!(observed.output_tokens, Some(0)),
            }
            assert_eq!(observed.cache_read_tokens, None);
            assert_eq!(observed.reasoning_tokens, None);
            let bounded = observe_usage(&response, api, 1);
            assert_eq!(bounded.input_tokens, None);
            assert_eq!(bounded.output_tokens, None);
        }
    }

    #[test]
    fn missing_subcounts_never_become_known_zero() {
        let mut response = response();
        response.usage = Usage::new().input_tokens(100).output_tokens(30);
        assert_eq!(
            observe_usage(&response, ProviderApi::AnthropicMessages, 0).input_tokens,
            None
        );
        assert_eq!(
            observe_usage(&response, ProviderApi::GeminiGenerateContent, 0).output_tokens,
            None
        );
    }

    #[test]
    fn cost_requires_observed_categories_and_known_rates() {
        let mut observed = ObservedUsage {
            input_tokens: Some(7),
            output_tokens: Some(2),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            ..Default::default()
        };
        let mut rates = ModelCost {
            input: 1.0,
            output: 2.0,
            ..Default::default()
        };
        let api = ProviderApi::AnthropicMessages;
        assert_eq!(
            observed.estimated_cost(api, &rates),
            Some(11.0 / 1_000_000.0)
        );
        observed.cache_write_tokens = None;
        assert_eq!(observed.estimated_cost(api, &rates), None);
        observed.cache_write_tokens = Some(0);
        rates.output = 0.0;
        assert_eq!(observed.estimated_cost(api, &rates), None);
    }

    #[test]
    fn gemini_reasoning_is_billed_once() {
        let observed = ObservedUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            reasoning_tokens: Some(3),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            ..Default::default()
        };
        let rates = ModelCost {
            input: 1.0,
            output: 1.0,
            ..Default::default()
        };
        for (api, tokens) in [
            (ProviderApi::GeminiGenerateContent, 15.0),
            (ProviderApi::OpenAiResponses, 12.0),
        ] {
            let cost = observed.estimated_cost(api, &rates).unwrap();
            assert!((cost - tokens / 1_000_000.0).abs() < f64::EPSILON);
        }
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..Default::default()
        })]
        #[test]
        fn cache_inclusive_protocols_charge_each_input_token_once(
            input in 1u64..10_000,
            output in 0u64..10_000,
            cache in 0u64..10_000,
        ) {
            let cache = cache.min(input);
            let observed = ObservedUsage {
                input_tokens: Some(input), output_tokens: Some(output),
                cache_read_tokens: Some(cache), cache_write_tokens: Some(0), reasoning_tokens: Some(0),
                ..Default::default()
            };
            let rates = ModelCost { input: 1.0, output: 1.0, cache_read: 1.0, ..Default::default() };
            for api in [ProviderApi::OpenAiResponses, ProviderApi::OpenAiCodexResponses,
                ProviderApi::OpenAiCompletions, ProviderApi::GeminiGenerateContent,
                ProviderApi::DeepSeekChat, ProviderApi::OllamaChat] {
                let cost = observed.estimated_cost(api, &rates).unwrap();
                prop_assert!((cost - (input + output) as f64 / 1_000_000.0).abs() < f64::EPSILON);
            }
            let cost = observed.estimated_cost(ProviderApi::AnthropicMessages, &rates).unwrap();
            prop_assert!((cost - (input + output + cache) as f64 / 1_000_000.0).abs() < f64::EPSILON);
        }

        #[test]
        fn optional_counters_are_lossless(
            counters in proptest::array::uniform6(proptest::option::of(prop_oneof![Just(0), any::<u64>()])),
        ) {
            let [input, output, total, cache_read, cache_write, reasoning] = counters;
            let mut response = response();
            response.usage = Usage::new()
                .input_tokens(input)
                .output_tokens(output)
                .total_tokens(total)
                .cached_input_tokens(cache_read)
                .cache_creation_input_tokens(cache_write)
                .reasoning_tokens(reasoning);
            for api in [ProviderApi::OpenAiResponses, ProviderApi::OpenAiCodexResponses,
                ProviderApi::OpenAiCompletions, ProviderApi::DeepSeekChat, ProviderApi::OllamaChat] {
                let observed = observe_usage(&response, api, 0);
                prop_assert_eq!(observed.input_tokens, input);
                prop_assert_eq!(observed.output_tokens, output);
                prop_assert_eq!(observed.total_tokens, total);
                prop_assert_eq!(observed.cache_read_tokens, cache_read);
                prop_assert_eq!(observed.cache_write_tokens, cache_write);
                prop_assert_eq!(observed.reasoning_tokens, reasoning);
            }
        }
    }
}
