use super::GpuCompute;
use crate::Error;
use regex_automata::{
    nfa::thompson::{Config, NFA, State, WhichCaptures},
    util::{look::Look, syntax},
};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex, OnceLock};

struct CompiledGpuRegex {
    nfa: NFA,
    program: Vec<u32>,
    looks: Vec<Look>,
    states: usize,
}

enum CachedGpuRegex {
    Invalid,
    Valid(Arc<CompiledGpuRegex>),
}

const MAX_GPU_REGEX_CACHE: usize = 256;

fn gpu_regex_cache() -> &'static Mutex<[FxHashMap<Box<str>, CachedGpuRegex>; 2]> {
    static CACHE: OnceLock<Mutex<[FxHashMap<Box<str>, CachedGpuRegex>; 2]>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new([FxHashMap::default(), FxHashMap::default()]))
}

fn compile_or_get_gpu_regex(
    pattern: &str,
    case_insensitive: bool,
) -> Result<Option<Arc<CompiledGpuRegex>>, Error> {
    let limit = crate::eval::active_max_regex_bytes();
    let use_default_cache = limit == crate::eval::DEFAULT_MAX_REGEX_BYTES;
    let slot = usize::from(case_insensitive);
    if use_default_cache
        && let Ok(guard) = gpu_regex_cache().lock()
        && let Some(cached) = guard[slot].get(pattern)
    {
        return Ok(match cached {
            CachedGpuRegex::Invalid => None,
            CachedGpuRegex::Valid(c) => Some(Arc::clone(c)),
        });
    }
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.size_limit(limit);
    builder.dfa_size_limit(limit);
    builder.case_insensitive(case_insensitive);
    if builder.build().is_err() {
        if use_default_cache && let Ok(mut guard) = gpu_regex_cache().lock() {
            if guard[slot].len() >= MAX_GPU_REGEX_CACHE {
                guard[slot].clear();
            }
            guard[slot].insert(Box::from(pattern), CachedGpuRegex::Invalid);
        }
        return Ok(None);
    }
    let nfa = NFA::compiler()
        .configure(
            Config::new()
                .which_captures(WhichCaptures::None)
                .nfa_size_limit(Some(limit)),
        )
        .syntax(syntax::Config::new().case_insensitive(case_insensitive))
        .build(pattern)
        .map_err(|e| Error::runtime(format!("GPU regex compilation: {e}")))?;
    let states = nfa.states().len();
    let state_words = states
        .checked_mul(4)
        .and_then(|n| n.checked_add(2))
        .ok_or_else(|| Error::runtime("GPU regex state range overflow"))?;
    let mut program = vec![0u32; state_words];
    program[0] = states as u32;
    program[1] = nfa.start_unanchored().as_usize() as u32;
    let mut looks = Vec::new();
    let mut transitions = Vec::new();
    for (i, state) in nfa.states().iter().enumerate() {
        transitions.clear();
        let (kind, look) = match state {
            State::ByteRange { trans } => {
                transitions.push([
                    trans.start as u32,
                    trans.end as u32,
                    trans.next.as_usize() as u32,
                ]);
                (0, 0)
            }
            State::Sparse(sparse) => {
                transitions.extend(
                    sparse
                        .transitions
                        .iter()
                        .map(|t| [t.start as u32, t.end as u32, t.next.as_usize() as u32]),
                );
                (0, 0)
            }
            State::Dense(dense) => {
                transitions.extend(
                    dense
                        .transitions
                        .iter()
                        .enumerate()
                        .filter(|(_, id)| id.as_usize() != 0)
                        .map(|(b, id)| [b as u32, b as u32, id.as_usize() as u32]),
                );
                (0, 0)
            }
            State::Look { look, next } => {
                if !looks.contains(look) {
                    looks.push(*look);
                }
                transitions.push([0, 0, next.as_usize() as u32]);
                (2, *look as u32)
            }
            State::Union { alternates } => {
                transitions.extend(alternates.iter().map(|id| [0, 0, id.as_usize() as u32]));
                (1, 0)
            }
            State::BinaryUnion { alt1, alt2 } => {
                transitions.extend([
                    [0, 0, alt1.as_usize() as u32],
                    [0, 0, alt2.as_usize() as u32],
                ]);
                (1, 0)
            }
            State::Capture { next, .. } => {
                transitions.push([0, 0, next.as_usize() as u32]);
                (1, 0)
            }
            State::Match { .. } => (3, 0),
            State::Fail => (4, 0),
        };
        let header = 2 + i * 4;
        let transition_offset = program.len() as u32;
        program[header..header + 4].copy_from_slice(&[
            kind,
            transition_offset,
            transitions.len() as u32,
            look,
        ]);
        program.extend(transitions.iter().copied().flatten());
    }
    let compiled = Arc::new(CompiledGpuRegex {
        nfa,
        program,
        looks,
        states,
    });
    if let Ok(mut guard) = gpu_regex_cache().lock() {
        if guard[slot].len() >= MAX_GPU_REGEX_CACHE {
            guard[slot].clear();
        }
        guard[slot].insert(
            Box::from(pattern),
            CachedGpuRegex::Valid(Arc::clone(&compiled)),
        );
    }
    Ok(Some(compiled))
}

impl GpuCompute {
    /// NFA transitions run on GPU; assertion metadata uses the same look matcher
    /// and Unicode tables as Rust's regex engine.
    pub(crate) fn regex_mask(
        &self,
        texts: &[Option<&str>],
        pattern: &str,
        flags: &str,
    ) -> Result<Vec<bool>, Error> {
        let Some(compiled) = compile_or_get_gpu_regex(pattern, flags.contains('i'))? else {
            return Ok(vec![false; texts.len()]);
        };
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let states = compiled.states;
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        if compiled.program.len() > max_words {
            return Err(Error::runtime("GPU regex program exceeds buffer limits"));
        }
        let scratch_words = states
            .checked_mul(3)
            .ok_or_else(|| Error::runtime("GPU regex scratch range overflow"))?;
        let row_limit = (max_words / scratch_words)
            .min(limits.max_compute_workgroups_per_dimension as usize * 64)
            .min(64);
        if row_limit == 0 {
            return Err(Error::runtime("GPU limits cannot hold regex scratch"));
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.regex, include_str!("shaders/regex.wgsl"), "main")?;
        let program = self.storage_buffer(bytemuck::cast_slice(&compiled.program))?;
        let looks = &compiled.looks;
        let nfa = &compiled.nfa;
        let mut result = Vec::with_capacity(texts.len());
        let mut position = 0;
        let mut input: Vec<u32> = Vec::new();
        while position < texts.len() {
            let mut end = position;
            let mut total_data_words = 0usize;
            while end < texts.len() && (end - position) < row_limit {
                let bytes_len = texts[end].unwrap_or("").len();
                let words = bytes_len
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(2))
                    .ok_or_else(|| Error::runtime("GPU regex text size overflow"))?;
                if words.checked_add(5).is_none_or(|n| n > max_words) {
                    return Err(Error::runtime("GPU regex text exceeds buffer limits"));
                }
                let next_count = end - position + 1;
                if end > position && 1 + next_count * 4 + total_data_words + words > max_words {
                    break;
                }
                total_data_words += words;
                end += 1;
            }
            let count = end - position;
            let header_words = 1 + count * 4;
            input.clear();
            input.reserve(header_words + total_data_words);
            input.resize(header_words, 0);
            input[0] = count as u32;
            for (idx, &text) in texts[position..end].iter().enumerate() {
                let bytes = text.unwrap_or("").as_bytes();
                let data_offset = input.len() as u32;
                let rec = 1 + idx * 4;
                input[rec] = data_offset;
                input[rec + 1] = bytes.len() as u32;
                input[rec + 2] = text.is_some() as u32;
                input[rec + 3] = 0;
                if looks.is_empty() && text.is_some_and(|t| t.is_ascii()) {
                    const BOUNDARY: u32 = 1u32 << 31;
                    for &b in bytes {
                        input.extend([b as u32, BOUNDARY]);
                    }
                    input.extend([0, BOUNDARY]);
                } else {
                    for at in 0..=bytes.len() {
                        let mut assertions = if text.is_some_and(|t| t.is_char_boundary(at)) {
                            1u32 << 31
                        } else {
                            0
                        };
                        for &look in looks {
                            if nfa.look_matcher().matches(look, bytes, at) {
                                assertions |= look as u32;
                            }
                        }
                        input.extend([bytes.get(at).copied().unwrap_or(0) as u32, assertions]);
                    }
                }
            }
            position = end;
            let input_buf = self.storage_buffer(bytemuck::cast_slice(&input))?;
            let scratch = self.zeroed_storage_buffer((count * scratch_words * 4) as u64)?;
            let output = self.zeroed_storage_buffer((count * 4) as u64)?;
            let group = self.checked(|device, _| {
                let entries = super::bind_entries([&program, &input_buf, &scratch, &output]);
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("regex NFA"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &entries,
                })
            })?;
            self.dispatch(&kernel, &[&group], [count.div_ceil(64) as u32, 1, 1])?;
            self.regex_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bytes = self.read_buffer(&output)?;
            result.extend(
                bytemuck::cast_slice::<u8, u32>(&bytes)
                    .iter()
                    .map(|&b| b != 0),
            );
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn regex_nfa_matches_rust_unicode_assertions_empty_and_flags() {
        let gpu = GpuCompute::new().unwrap();
        let texts = [
            None,
            Some(""),
            Some("a"),
            Some("ba"),
            Some("ababc"),
            Some("a\nb"),
            Some("a\r\nb"),
            Some("Привет мир"),
            Some("café"),
            Some("cafe\u{301}"),
            Some("Σςσ"),
            Some("İstanbul"),
            Some("😀a😀"),
            Some("foo_bar"),
            Some("123"),
            Some("a\0b"),
        ];
        for pattern in [
            "",
            "a",
            "^a$",
            "a|bc",
            "(ab)*c?",
            "(?:a?)*",
            "a{2,4}",
            "a.*b",
            "(?s)a.*b",
            "(?m)^b$",
            "(?mR)^a$",
            "\\A.*\\z",
            "\\b\\w+\\b",
            "\\B",
            "(?-u:\\b)[a-z]+",
            "(?-u:\\B)",
            "\\p{Greek}+",
            "[[:alpha:]]+",
            "\\d+",
            "[^a]+",
            "😀+",
            "Привет",
            "Σ",
            "i",
            "a\\x00b",
            "\\b{start}a",
            "a\\b{end}",
            "\\b{start-half}a",
            "a\\b{end-half}",
        ] {
            for flags in ["", "i"] {
                let mut builder = regex::RegexBuilder::new(pattern);
                builder.case_insensitive(flags.contains('i'));
                let reference = builder.build().unwrap();
                let expected: Vec<bool> = texts
                    .iter()
                    .map(|text| text.is_some_and(|t| reference.is_match(t)))
                    .collect();
                assert_eq!(
                    gpu.regex_mask(&texts, pattern, flags).unwrap(),
                    expected,
                    "pattern {pattern:?}, flags {flags}"
                );
            }
        }
        assert!(gpu.regex_dispatches() > 0);
        let before = gpu.regex_dispatches();
        assert_eq!(
            gpu.regex_mask(&texts, "[invalid", "").unwrap(),
            vec![false; texts.len()]
        );
        assert_eq!(gpu.regex_dispatches(), before);
    }
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn regex_limits_are_errors_without_cpu_matching_fallback() {
        let mut options = super::super::GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 1024;
        let gpu = GpuCompute::with_options(options).unwrap();
        let huge_text = "a".repeat(1000);
        assert!(
            gpu.regex_mask(&[Some(&huge_text)], "a", "")
                .unwrap_err()
                .to_string()
                .contains("text exceeds buffer limits")
        );
        assert!(
            gpu.regex_mask(&[Some("a")], "a{1000}", "")
                .unwrap_err()
                .to_string()
                .contains("program exceeds buffer limits")
        );
        assert_eq!(gpu.regex_dispatches(), 0);
        let texts = [Some("aaa"), None, Some("b"), Some("ba")];
        assert_eq!(
            gpu.regex_mask(&texts, "a", "").unwrap(),
            [true, false, false, true]
        );
    }
}
