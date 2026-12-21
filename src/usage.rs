//! Numeric usage from completed decoder passes or a provider's final event.
//! A cache hit is part of the input. Adding it again would double count.
//! No prompts, credentials, tool arguments or generated text live here.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub(crate) input: u32,
    pub(crate) output: u32,
    pub(crate) cached: Option<u32>,
    pub(crate) window: Option<Window>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Window {
    pub capacity: u32,
    pub reserve: u32,
}
impl Sample {
    pub(crate) fn local(
        input: usize,
        output: usize,
        cached: usize,
        capacity: usize,
        reserve: usize,
    ) -> Self {
        // The local context cap bounds every counter before inference.
        debug_assert!(cached <= input && input + reserve <= capacity && output <= reserve);
        Self {
            input: input as u32,
            output: output as u32,
            cached: Some(cached as u32),
            window: Some(Window {
                capacity: capacity as u32,
                reserve: reserve as u32,
            }),
        }
    }
    pub(crate) fn cloud(value: &Value) -> Option<Self> {
        // Treat malformed or absent accounting as unavailable. A valid
        // answer remains useful without optional provider metadata.
        let count = |v: &Value| u32::try_from(v.as_u64()?).ok();
        let input = count(&value["input_tokens"])?;
        let output = count(&value["output_tokens"])?;
        if input == 0
            || (!value["total_tokens"].is_null()
                && value["total_tokens"].as_u64() != Some(u64::from(input) + u64::from(output)))
        {
            return None;
        }
        let cached = count(&value["input_tokens_details"]["cached_tokens"]).filter(|n| *n <= input);
        Some(Self {
            input,
            output,
            cached,
            window: None,
        })
    }
}

/// Last prompt occupancy and totals describe different things. A seven
/// step task can legitimately process more than one context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Usage {
    pub calls: u32,
    pub input: u64,
    pub output: u64,
    pub cached: Option<u64>,
    pub last: Sample,
}
impl Usage {
    pub fn record(slot: &mut Option<Self>, sample: Sample) {
        let mut sum = slot.unwrap_or(Self {
            calls: 0,
            input: 0,
            output: 0,
            cached: Some(0),
            last: sample,
        });
        if sum.last.window.is_some() != sample.window.is_some() {
            return;
        }
        // An inconsistent earlier measurement must not become a plausible
        // total by wrapping, or turn unknown cache reuse into zero.
        let (Some(calls), Some(input), Some(output)) = (
            sum.calls.checked_add(1),
            sum.input.checked_add(sample.input.into()),
            sum.output.checked_add(sample.output.into()),
        ) else {
            *slot = None;
            return;
        };
        sum.calls = calls;
        sum.input = input;
        sum.output = output;
        sum.cached = sum
            .cached
            .zip(sample.cached)
            .and_then(|(a, b)| a.checked_add(b.into()))
            .filter(|n| *n <= input);
        sum.last = sample;
        *slot = Some(sum);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn provider_counters_do_not_double_count_or_infer_unreported_reuse() {
        let mut total = None;
        let mut value = json!({"input_tokens":127,"output_tokens":9,"total_tokens":136,"input_tokens_details":{"cached_tokens":112}});
        Usage::record(&mut total, Sample::cloud(&value).unwrap());
        assert_eq!(total.unwrap().cached, Some(112));
        value["input_tokens_details"]["cached_tokens"] = json!(128);
        Usage::record(&mut total, Sample::cloud(&value).unwrap());
        let sum = total.unwrap();
        assert_eq!(
            (sum.calls, sum.input, sum.output, sum.cached),
            (2, 254, 18, None)
        );
        for invalid in [
            json!(null),
            json!({"input_tokens":8,"output_tokens":-3}),
            json!({"input_tokens":4,"output_tokens":3,"total_tokens":8}),
            json!({"input_tokens":u64::MAX,"output_tokens":1}),
        ] {
            assert!(Sample::cloud(&invalid).is_none());
        }
    }
}
