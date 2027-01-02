/// HTTP-based LLM scorer using a local llama-server instance.
///
/// Sends scoring requests to a llama-server process via HTTP.
/// This avoids the segfault issues of in-process llama.cpp usage
/// and isolates the model in a separate process.
///
/// The server should be started separately (e.g., via systemd):
///   llama-server -m ~/.local/share/bonolith/models/qwen2.5-1.5b-instruct-q4_k_m.gguf \
///     --host 127.0.0.1 --port 8080 --ctx-size 512

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use super::{LlmScorer, NEUTRAL_SCORE};

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8080";
const SCORE_TIMEOUT: Duration = Duration::from_millis(500);
const HEALTH_TIMEOUT: Duration = Duration::from_millis(200);
/// Hard ceiling for a scoring request (send + response headers + body).
/// `timeout_recv_body` alone leaves header wait unbounded, so a cold-KV
/// llama-server used to be able to stall Space for several seconds.
const SCORE_GLOBAL_TIMEOUT: Duration = Duration::from_millis(1500);
/// Cap on the header-response wait specifically. llama-server is
/// non-streaming and only writes headers after generation completes, so
/// this bounds the "silence before the first byte" window that the
/// body-recv timeout misses.
const SCORE_RECV_RESPONSE_TIMEOUT: Duration = Duration::from_millis(1200);
/// How long to short-circuit after an observed failure before probing
/// again. Previously the `warned` latch was permanent, so a transient 503
/// silently disabled the LLM signal for the rest of the process life
/// (the "LLM warned 一方向性 (v1.2.3)" incident). 30 s is short enough to
/// self-heal after a restart of llama-server and long enough that a
/// wedged server doesn't get pounded on every keystroke.
const WARNED_COOLDOWN: Duration = Duration::from_secs(30);
/// Scoring band of `logprob_to_score`: lowest score and width (0.3–0.9).
const SCORE_BAND_MIN: f64 = 0.3;
const SCORE_BAND_WIDTH: f64 = 0.6;
/// Generation budget per candidate: tokens per char (kanji can take more
/// than one token), slack, and a cap that still bounds a runaway server.
const PREDICT_TOKENS_PER_CHAR: u32 = 3;
const PREDICT_TOKENS_SLACK: u32 = 4;
const PREDICT_TOKENS_MAX: u32 = 256;

/// LLM scorer that communicates with a local llama-server via HTTP.
pub struct HttpLlamaScorer {
    endpoint: String,
    agent: ureq::Agent,
    /// Unix epoch (seconds) at which the last failure was observed.
    /// 0 = no known failure. Non-zero within `WARNED_COOLDOWN` = short-
    /// circuit HTTP for this window; older stamps re-arm the probe so the
    /// scorer can self-heal after transient server hiccups instead of
    /// latching off for the process lifetime.
    warned_at: AtomicU64,
}

#[derive(Serialize)]
struct CompletionRequest {
    prompt: String,
    n_predict: u32,
    temperature: f64,
    cache_prompt: bool,
    /// GBNF grammar. When set to a single-literal rule, it teacher-forces the
    /// model to emit exactly that string so we can read the per-token logprob
    /// of the candidate surface. Empty string = unconstrained (warm-up only).
    #[serde(skip_serializing_if = "String::is_empty")]
    grammar: String,
    /// Number of top token probabilities to return. Must be >= 1 for the
    /// server to populate `completion_probabilities`.
    n_probs: u32,
}

#[derive(Deserialize)]
struct CompletionResponse {
    /// Per-emitted-token info. With a grammar forcing the candidate string,
    /// each entry's `logprob` is the model's log P(token | context + prefix).
    #[serde(default)]
    completion_probabilities: Vec<TokenLogprob>,
}

#[derive(Deserialize)]
struct TokenLogprob {
    /// The emitted token's text. The grammar appends a trailing end-of-text
    /// token after the candidate literal, which comes back with an empty
    /// string here; its logprob is noise (probability of *stopping* after the
    /// surface) and must be excluded from the candidate's score.
    token: String,
    logprob: f64,
}

/// Escape a string into a GBNF double-quoted literal.
///
/// GBNF's string literal shares JSON's escape set: `\"`, `\\`, `\n`, `\r`,
/// `\t`, and `\uXXXX` for anything else non-printable. The prior version only
/// covered `\\` / `\"`, so a candidate carrying a literal newline (possible
/// via dictionary import of user-supplied entries) would break the grammar
/// and either fail the request or leak the raw byte into the parser.
fn gbnf_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 12);
    out.push_str("root ::= \"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// True when `c` is a control character the scorer refuses to send as part
/// of a candidate. Everyday text has none; a leaked control byte from a
/// user-imported dictionary entry cannot carry a semantic signal anyway.
fn is_unscorable_control(c: char) -> bool {
    let n = c as u32;
    n < 0x20 || n == 0x7F
}

/// Map a mean per-token log-probability (content tokens only) to the 0.3–0.9
/// scoring band used by the reranker. With the end-of-text token excluded, a
/// contextually strong surface scores around -1..-3; the band's lower end is
/// set to -13 because the default 1.5B model's logprobs run more negative than
/// the 0.5B's, and clamping correct-but-low candidates (~-11) to the floor
/// would collapse them into ties.
fn logprob_to_score(avg_logprob: f64) -> f64 {
    const LO: f64 = -13.0; // → SCORE_BAND_MIN (0.3)
    const HI: f64 = -2.0; // → SCORE_BAND_MIN + SCORE_BAND_WIDTH (0.9)
    let t = ((avg_logprob - LO) / (HI - LO)).clamp(0.0, 1.0);
    SCORE_BAND_MIN + t * SCORE_BAND_WIDTH
}

impl HttpLlamaScorer {
    /// Build a scorer for `endpoint` without requiring the server to be up,
    /// with the failure cooldown already armed: `is_available()` is false
    /// for the first `WARNED_COOLDOWN`, so reranks keep dictionary order,
    /// and the first score() after it re-probes the server.
    ///
    /// Used at engine startup when the health check fails (the IME often
    /// starts before llama-server has loaded its model — e.g. right after
    /// install.sh restarts both). The old fallback was MockScorer for the
    /// whole process lifetime, which silently reordered candidates toward
    /// kanji-dense rare words (気が → 帰臥, こと → 古都, 人 → 匪徒) until the
    /// IME was restarted.
    pub fn new_deferred(endpoint: &str) -> Self {
        let scorer = Self {
            endpoint: endpoint.to_string(),
            agent: Self::scoring_agent(),
            warned_at: AtomicU64::new(0),
        };
        scorer.mark_failed();
        scorer
    }

    /// `new_deferred` on the default (or `BONOLITH_LLM_ENDPOINT`) endpoint.
    pub fn deferred_default_endpoint() -> Self {
        Self::new_deferred(&Self::default_endpoint())
    }

    fn default_endpoint() -> String {
        std::env::var("BONOLITH_LLM_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string())
    }

    /// Agent for scoring requests. `timeout_global` is the hard ceiling:
    /// without it a llama-server whose KV is cold (or whose parent process
    /// wedged) could stall Space indefinitely because header-response wait
    /// defaults to unbounded.
    fn scoring_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(HEALTH_TIMEOUT))
            .timeout_recv_response(Some(SCORE_RECV_RESPONSE_TIMEOUT))
            .timeout_recv_body(Some(SCORE_TIMEOUT))
            .timeout_global(Some(SCORE_GLOBAL_TIMEOUT))
            .build()
            .new_agent()
    }

    /// Connect to a llama-server at the given endpoint.
    /// Returns None if the server is not reachable.
    pub fn new(endpoint: &str) -> Option<Self> {
        let health_agent = ureq::Agent::config_builder()
            .timeout_connect(Some(HEALTH_TIMEOUT))
            .timeout_recv_body(Some(HEALTH_TIMEOUT))
            .build()
            .new_agent();

        // Health check
        let url = format!("{}/health", endpoint);
        match health_agent.get(&url).call() {
            Ok(resp) => {
                if resp.status() == ureq::http::StatusCode::OK {
                    info!("HttpLlamaScorer: connected to {}", endpoint);
                } else {
                    warn!(
                        "HttpLlamaScorer: server at {} returned status {}",
                        endpoint,
                        resp.status()
                    );
                    return None;
                }
            }
            Err(e) => {
                info!("HttpLlamaScorer: server not available at {}: {}", endpoint, e);
                return None;
            }
        }

        Some(Self {
            endpoint: endpoint.to_string(),
            agent: Self::scoring_agent(),
            warned_at: AtomicU64::new(0),
        })
    }

    /// Return the current unix time in seconds, or 0 if the clock is
    /// pre-epoch (never — but avoid panicking).
    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// True if we are currently inside the fail-fast cooldown window.
    fn cooldown_active(&self) -> bool {
        let warned_at = self.warned_at.load(Ordering::Relaxed);
        if warned_at == 0 {
            return false;
        }
        Self::now_secs().saturating_sub(warned_at) < WARNED_COOLDOWN.as_secs()
    }

    /// Mark that a request just failed. Returns true if this is the first
    /// failure of a new cooldown window (i.e., the previous window had
    /// already elapsed or this is the very first failure) — callers use
    /// that to decide `warn!` vs `debug!`.
    fn mark_failed(&self) -> bool {
        let was_fresh = !self.cooldown_active();
        self.warned_at.store(Self::now_secs(), Ordering::Relaxed);
        was_fresh
    }

    /// Connect to the default endpoint, checking BONOLITH_LLM_ENDPOINT env var.
    pub fn from_default_endpoint() -> Option<Self> {
        Self::new(&Self::default_endpoint())
    }

    /// Score a candidate by its contextual log-probability.
    ///
    /// Sends the context as the prompt and a GBNF grammar that forces the model
    /// to emit exactly `candidate`, then reads back the per-token logprobs the
    /// server reports. Their mean is log P(candidate | context) per token — a
    /// genuine semantic signal that can disambiguate homophones (箸/橋/端,
    /// 機械/機会) the dictionary + connection-cost layer cannot.
    fn score_by_logprob(&self, context: &str, candidate: &str) -> f64 {
        // Fast-fail: once the server has been observed unreachable
        // (e.g., user ran `bonolith llm off` mid-session), skip the HTTP
        // round-trip entirely and return the neutral score so we
        // don't pay the connect-timeout per keystroke. The cooldown lets
        // the scorer re-probe after `WARNED_COOLDOWN` so a transient 503
        // no longer disables scoring for the process lifetime.
        if self.cooldown_active() {
            return NEUTRAL_SCORE;
        }
        if candidate.is_empty() {
            return NEUTRAL_SCORE;
        }
        // A candidate carrying a control byte (leaked via dictionary import
        // of user-supplied entries) has no semantic signal to score, and
        // even with the expanded GBNF escaping it would only confuse the
        // model. Stay neutral without the round-trip.
        if candidate.chars().any(is_unscorable_control) {
            debug!(
                "HttpLlamaScorer: candidate contains control char, staying neutral"
            );
            return NEUTRAL_SCORE;
        }

        let url = format!("{}/completion", self.endpoint);
        // The grammar stops generation once the literal is complete; this is
        // just an upper bound. Kanji can take >1 token each, so budget 3
        // tokens per char plus slack. The prior 48 cap silently truncated
        // longer surfaces (「取り組みたいと思います」etc.); 256 keeps every
        // realistic reranker candidate inside the budget while still bounding
        // a runaway server.
        let n_predict = (candidate.chars().count() as u32 * PREDICT_TOKENS_PER_CHAR
            + PREDICT_TOKENS_SLACK)
            .min(PREDICT_TOKENS_MAX);

        let req = CompletionRequest {
            prompt: context.to_string(),
            n_predict,
            temperature: 0.0,
            cache_prompt: true,
            grammar: gbnf_string_literal(candidate),
            n_probs: 1,
        };

        let resp = match self.agent.post(&url).send_json(&req) {
            Ok(r) => r,
            Err(e) => {
                if self.mark_failed() {
                    warn!("HttpLlamaScorer: completion request failed: {}", e);
                } else {
                    debug!("HttpLlamaScorer: completion request failed: {}", e);
                }
                return NEUTRAL_SCORE;
            }
        };

        let body: CompletionResponse = match resp.into_body().read_json() {
            Ok(b) => b,
            Err(e) => {
                // Body-read / JSON-parse failures leave the caller with no
                // signal for this candidate. Arm the cooldown so the rest
                // of the rerank pass sees `is_available() == false` and
                // falls back to dictionary order rather than mixing real
                // scores with the neutral fallback (Devin PR #6 #2).
                if self.mark_failed() {
                    warn!("HttpLlamaScorer: failed to parse response: {}", e);
                } else {
                    debug!("HttpLlamaScorer: failed to parse response: {}", e);
                }
                return NEUTRAL_SCORE;
            }
        };

        // Sum only the candidate's own (non-empty) tokens. The trailing
        // end-of-text token the grammar emits comes back with an empty string
        // and a high-variance logprob unrelated to which reading is correct;
        // including it corrupts the ranking (e.g. 橋 losing to 端).
        let content: Vec<f64> = body
            .completion_probabilities
            .iter()
            .filter(|p| !p.token.is_empty())
            .map(|p| p.logprob)
            .collect();
        if content.is_empty() {
            // Server didn't return per-token probs (n_probs unsupported), or
            // only the end token came back — either way we cannot produce a
            // real score for this or any subsequent candidate in the pass.
            // Arm the cooldown so `is_available()` flips false and the
            // rerank halts to dictionary order (Devin PR #6 #2).
            if self.mark_failed() {
                warn!(
                    "HttpLlamaScorer: response carried no per-token probs; halting rerank",
                );
            } else {
                debug!(
                    "HttpLlamaScorer: response carried no per-token probs; halting rerank",
                );
            }
            return NEUTRAL_SCORE;
        }

        let avg = content.iter().sum::<f64>() / content.len() as f64;
        let score = logprob_to_score(avg);

        debug!(
            "HttpLlamaScorer: candidate='{}' ntok={} avg_logprob={:.3} score={:.3}",
            candidate,
            content.len(),
            avg,
            score,
        );

        score
    }
}

impl LlmScorer for HttpLlamaScorer {
    fn score(&self, context: &str, candidate: &str) -> f64 {
        self.score_by_logprob(context, candidate)
    }

    fn is_available(&self) -> bool {
        !self.cooldown_active()
    }

    fn warm_cache(&self, context: &str) {
        if context.is_empty() || self.cooldown_active() {
            return;
        }
        // Send a no-generation request to warm the server's KV cache
        let url = format!("{}/completion", self.endpoint);
        let req = CompletionRequest {
            prompt: context.to_string(),
            n_predict: 0,
            temperature: 0.0,
            cache_prompt: true,
            grammar: String::new(),
            n_probs: 0,
        };
        if let Err(e) = self.agent.post(&url).send_json(&req) {
            if self.mark_failed() {
                warn!("HttpLlamaScorer: warm_cache failed: {}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gbnf_literal_wraps_and_escapes() {
        assert_eq!(gbnf_string_literal("箸"), "root ::= \"箸\"");
        // Backslashes and quotes must be escaped so the grammar stays valid.
        assert_eq!(gbnf_string_literal("a\"b\\c"), "root ::= \"a\\\"b\\\\c\"");
    }

    #[test]
    fn gbnf_literal_escapes_whitespace_controls() {
        // A stray \n / \r / \t leaked in via dictionary import would otherwise
        // break the grammar mid-literal; GBNF (JSON-style) accepts these
        // named escapes.
        assert_eq!(gbnf_string_literal("a\nb"), "root ::= \"a\\nb\"");
        assert_eq!(gbnf_string_literal("a\rb"), "root ::= \"a\\rb\"");
        assert_eq!(gbnf_string_literal("a\tb"), "root ::= \"a\\tb\"");
    }

    #[test]
    fn gbnf_literal_escapes_other_control_chars_as_unicode() {
        // 0x00-0x1F (except the named ones above) and 0x7F fall through to
        // the \uXXXX form so the grammar still parses.
        assert_eq!(gbnf_string_literal("\x01"), "root ::= \"\\u0001\"");
        assert_eq!(gbnf_string_literal("\x7f"), "root ::= \"\\u007F\"");
    }

    #[test]
    fn control_char_detector_covers_c0_and_del() {
        assert!(is_unscorable_control('\x00'));
        assert!(is_unscorable_control('\x1F'));
        assert!(is_unscorable_control('\x7F'));
        assert!(!is_unscorable_control(' '));
        assert!(!is_unscorable_control('箸'));
    }

    #[test]
    fn logprob_score_is_monotonic_and_banded() {
        // Higher (less negative) log-prob → higher score.
        assert!(logprob_to_score(-4.0) > logprob_to_score(-8.0));
        assert!(logprob_to_score(-8.0) > logprob_to_score(-12.0));
        // Clamped to the 0.3–0.9 band at the extremes.
        assert!((logprob_to_score(0.0) - 0.9).abs() < 1e-9);
        assert!((logprob_to_score(-100.0) - 0.3).abs() < 1e-9);
    }

    /// Live homophone discrimination against a running llama-server.
    /// Ignored by default (needs the server); run with:
    ///   cargo test --lib http_scorer -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_homophone_discrimination() {
        let scorer = match HttpLlamaScorer::from_default_endpoint() {
            Some(s) => s,
            None => {
                eprintln!("no llama-server reachable; skipping");
                return;
            }
        };
        // (context, correct surface, competing surface)
        let cases = [
            ("ご飯を食べるための", "箸", "橋"),
            ("川にかかった", "橋", "箸"),
            ("工場の", "機械", "機会"),
            ("またとない", "機会", "機械"),
            ("労働組合と会社が", "交渉", "高尚"),
        ];
        let mut correct = 0;
        for (ctx, good, bad) in cases {
            let sg = scorer.score(ctx, good);
            let sb = scorer.score(ctx, bad);
            let ok = sg > sb;
            correct += ok as usize;
            println!(
                "ctx={ctx:?} {good}={sg:.3} {bad}={sb:.3} -> {}",
                if ok { "OK" } else { "MISS" }
            );
        }
        // The model isn't perfect, but it should clear a clear majority.
        assert!(correct >= 4, "only {correct}/5 homophone cases correct");
    }

    /// A scorer built while llama-server is down starts in cooldown: the
    /// rerank keeps dictionary order and score() makes no network call.
    /// Once the cooldown has elapsed it is eligible to re-probe.
    #[test]
    fn deferred_scorer_starts_unavailable_then_reprobes() {
        // Port 1: nothing listens, and score() must not even try.
        let scorer = HttpLlamaScorer::new_deferred("http://127.0.0.1:1");
        assert!(!scorer.is_available());
        assert_eq!(scorer.score("", "テスト"), 0.5);
        // Simulate the cooldown having elapsed.
        let past = HttpLlamaScorer::now_secs().saturating_sub(WARNED_COOLDOWN.as_secs() + 1);
        scorer.warned_at.store(past, Ordering::Relaxed);
        assert!(scorer.is_available());
    }
}
