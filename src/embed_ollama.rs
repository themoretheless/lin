//! Ollama HTTP embedder (`feature = "embed-ollama"`).
//!
//! POST `{base}/api/embeddings` with `{ "model", "prompt" }` → `{ "embedding": [f32…] }`.
//! Blocking (`Embedder::embed` is sync). Default hashing embedder stays the Db default.

use std::sync::Arc;
use std::time::Duration;

use crate::embed::{EmbedConcurrencyLimiter, Embedder};
use crate::error::Error;

/// Neural embeddings via a local [Ollama](https://ollama.com) server (`LIN-1111`, `LIN-1115`, `LIN-1116`).
#[derive(Debug, Clone)]
pub struct OllamaEmbedder {
    id: String,
    dim: usize,
    base_url: String,
    endpoint_url: String,
    model: String,
    agent: ureq::Agent,
    zero_vec: Arc<[f32]>,
    limiter: Option<Arc<EmbedConcurrencyLimiter>>,
    timeout: Option<Duration>,
    strict_mode: bool,
}

impl OllamaEmbedder {
    /// `embed_id` like `nomic-embed-text/768` (model name + `/dim`).
    /// `base_url` e.g. `http://127.0.0.1:11434`.
    pub fn new(base_url: impl Into<String>, embed_id: impl Into<String>) -> Result<Self, Error> {
        Self::build_internal(base_url.into(), embed_id.into(), None)
    }

    /// Construct an [`OllamaEmbedder`] with an explicit global HTTP RPC timeout (`D28`: `LIN-1116`).
    pub fn with_timeout(
        base_url: impl Into<String>,
        embed_id: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, Error> {
        Self::build_internal(base_url.into(), embed_id.into(), Some(timeout))
    }

    fn build_internal(
        base_url: String,
        id: String,
        timeout: Option<Duration>,
    ) -> Result<Self, Error> {
        let (model, dim) = if let Some((m, suffix)) = id.rsplit_once('/') {
            let parsed = suffix.parse::<usize>().map_err(|_| {
                Error::runtime(format!(
                    "ollama embedder: invalid dimension suffix in embed_id `{id}`"
                ))
            })?;
            if parsed == 0 || m.trim().is_empty() {
                return Err(Error::runtime(format!(
                    "ollama embedder: embed_id `{id}` must have a non-empty model and dimension > 0"
                )));
            }
            (m.to_string(), parsed)
        } else {
            if id.trim().is_empty() {
                return Err(Error::runtime("ollama embedder: embed_id is empty"));
            }
            (id.clone(), 768)
        };
        let base = base_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err(Error::runtime("ollama base_url is empty"));
        }
        let lower_scheme = base.as_bytes().get(..8).map(|b| b.to_ascii_lowercase());
        let (is_http, after_scheme) =
            if base.len() >= 7 && base.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
                (true, &base[7..])
            } else if lower_scheme.as_deref() == Some(b"https://") {
                (false, &base[8..])
            } else {
                return Err(Error::runtime(
                    "ollama base_url must start with http:// or https://",
                ));
            };
        let authority = after_scheme.split('/').next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return Err(Error::runtime("ollama base_url has invalid authority"));
        }
        if is_http {
            let host_part = if let Some(rest) = authority.strip_prefix('[') {
                let end = rest
                    .find(']')
                    .ok_or_else(|| Error::runtime("invalid IPv6 host in ollama base_url"))?;
                &authority[..end + 2]
            } else {
                authority.split(':').next().unwrap_or("")
            };
            if !host_part.eq_ignore_ascii_case("localhost")
                && host_part != "127.0.0.1"
                && host_part != "[::1]"
            {
                return Err(Error::runtime("remote HTTP requires TLS (https://)"));
            }
        }
        let endpoint_url = format!("{base}/api/embeddings");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout.unwrap_or(Duration::from_secs(60))))
            .http_status_as_error(false)
            .build()
            .into();
        let zero_vec: Arc<[f32]> = Arc::from(vec![0f32; dim]);
        Ok(Self {
            id,
            dim,
            base_url: base,
            endpoint_url,
            model,
            agent,
            zero_vec,
            limiter: None,
            timeout,
            strict_mode: false,
        })
    }

    /// Configure a bounded concurrency permit semaphore (`D28`: `LIN-1115`).
    pub fn with_max_concurrency(mut self, max_in_flight: usize) -> Self {
        self.limiter = Some(EmbedConcurrencyLimiter::new(max_in_flight));
        self
    }

    /// Enable strict remote failure mode so DML / transactions roll back on HTTP/transport error (`LIN-1111`).
    pub fn with_strict_mode(mut self, strict: bool) -> Self {
        self.strict_mode = strict;
        self
    }

    /// Current active in-flight HTTP embedding requests (`LIN-1115`).
    pub fn active_in_flight(&self) -> usize {
        self.limiter.as_ref().map_or(0, |l| l.active_in_flight())
    }

    /// Peak concurrent in-flight HTTP embedding requests observed (`LIN-1115`).
    pub fn peak_in_flight(&self) -> usize {
        self.limiter.as_ref().map_or(0, |l| l.peak_in_flight())
    }

    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Strictly embed `text`, returning `Err` on HTTP non-2xx, timeout, connection reset, or bad JSON (`LIN-1111`, `LIN-1116`).
    pub fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, Error> {
        let _permit = match &self.limiter {
            Some(lim) => Some(lim.acquire(self.timeout)?),
            None => None,
        };
        let v = embed_ollama_endpoint(&self.agent, &self.endpoint_url, &self.model, text)?;
        if v.len() == self.dim {
            Ok(Arc::from(v))
        } else if v.is_empty() {
            Err(Error::corrupt(
                "ollama embed: empty embedding vector returned",
            ))
        } else {
            Err(Error::corrupt(format!(
                "ollama embed: dimension mismatch (expected {}, got {})",
                self.dim,
                v.len()
            )))
        }
    }

    /// Strictly embed a batch of texts, aborting immediately on the first HTTP or transport error (`LIN-1111`).
    pub fn try_embed_batch_strict(&self, texts: &[&str]) -> Result<Vec<Arc<[f32]>>, Error> {
        let mut out = Vec::with_capacity(texts.len());
        for &t in texts {
            out.push(self.try_embed_strict(t)?);
        }
        Ok(out)
    }
}

impl Embedder for OllamaEmbedder {
    fn id(&self) -> &str {
        &self.id
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, text: &str) -> Arc<[f32]> {
        match self.try_embed_strict(text) {
            Ok(v) => v,
            Err(_) => Arc::clone(&self.zero_vec),
        }
    }

    fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, Error> {
        OllamaEmbedder::try_embed_strict(self, text)
    }

    fn try_embed_batch_strict(&self, texts: &[&str]) -> Result<Vec<Arc<[f32]>>, Error> {
        OllamaEmbedder::try_embed_batch_strict(self, texts)
    }

    fn is_strict_remote(&self) -> bool {
        self.strict_mode
    }

    fn network_provider(&self) -> Option<&str> {
        Some("ollama")
    }
}

#[derive(serde::Serialize)]
struct OllamaEmbedReq<'a> {
    model: &'a str,
    prompt: &'a str,
}

#[derive(serde::Deserialize)]
struct OllamaEmbedResp {
    embedding: Vec<f32>,
}

fn embed_ollama_endpoint(
    agent: &ureq::Agent,
    endpoint_url: &str,
    model: &str,
    text: &str,
) -> Result<Vec<f32>, Error> {
    let body = OllamaEmbedReq {
        model,
        prompt: text,
    };
    let resp = agent
        .post(endpoint_url)
        .send_json(&body)
        .map_err(|e| Error::runtime(format!("ollama embed: {e}")))?;
    let status = resp.status();
    if !(200..300).contains(&status.as_u16()) {
        return Err(Error::runtime(format!(
            "ollama embed: HTTP {}",
            status.as_u16()
        )));
    }
    let parsed: OllamaEmbedResp = resp
        .into_body()
        .read_json()
        .map_err(|e| Error::runtime(format!("ollama embed json: {e}")))?;
    Ok(parsed.embedding)
}

#[cfg(test)]
fn embed_ollama(base_url: &str, model: &str, text: &str) -> Result<Vec<f32>, Error> {
    let agent = ureq::Agent::new_with_defaults();
    let endpoint_url = format!("{base_url}/api/embeddings");
    embed_ollama_endpoint(&agent, &endpoint_url, model, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn ollama_embedder_parses_embed_id() {
        let e = OllamaEmbedder::new("http://127.0.0.1:11434", "nomic-embed-text/768").unwrap();
        assert_eq!(e.id(), "nomic-embed-text/768");
        assert_eq!(e.dim(), 768);
        assert_eq!(e.model(), "nomic-embed-text");
    }

    #[test]
    fn ollama_embed_against_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("POST"), "{req}");
            let body = r#"{"embedding":[0.1,0.2,0.3,0.4]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let url = format!("http://{addr}");
        let v = embed_ollama(&url, "mock", "hello").expect("mock ollama");
        assert_eq!(v, vec![0.1, 0.2, 0.3, 0.4]);

        let e = OllamaEmbedder::new(&url, "mock/4").unwrap();
        // Second request — spin another accept by restarting is awkward; just check dims.
        assert_eq!(e.dim(), 4);
        assert_eq!(e.id(), "mock/4");
    }

    #[test]
    fn ollama_url_validation_rejects_userinfo_and_uppercase_remote_http() {
        assert!(OllamaEmbedder::new("http://127.0.0.1:80@evil.example", "m/4").is_err());
        assert!(OllamaEmbedder::new("HTTP://evil.example:11434", "m/4").is_err());
        assert!(OllamaEmbedder::new("ftp://localhost:11434", "m/4").is_err());
        assert!(OllamaEmbedder::new("http://[::1]:11434", "m/4").is_ok());
        assert!(OllamaEmbedder::new("HTTP://localhost:11434", "m/4").is_ok());
    }
}
