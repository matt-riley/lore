//! OpenAI-compatible embedding provider client.
//!
//! Response validation follows the v2 contract: bounded body, complete and
//! unique indices, expected dimensions, finite values, nonzero norm and no
//! partial vectors on a malformed batch. Results are mapped by validated
//! index, never by array position.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;

/// Lowercase hex encoding of a digest.
fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;

    let bytes = bytes.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Parse a provider endpoint this build can reach. The transport is plain HTTP
/// over a raw socket, so an `https` URL is refused rather than rewritten to
/// `http`, which would send memory text unencrypted or fail on port 443. TLS
/// needs its own dependency decision first.
fn plaintext_endpoint(endpoint: &str, label: &str) -> Result<url::Url, ProviderError> {
    let parsed = url::Url::parse(endpoint)
        .map_err(|_| ProviderError::Config(format!("invalid {label} URL")))?;
    match parsed.scheme() {
        "http" if parsed.host_str().is_some() => Ok(parsed),
        "http" => Err(ProviderError::Config(format!("{label} needs a host"))),
        "https" => Err(ProviderError::Config(format!(
            "{label} must be http: https is not supported by this build"
        ))),
        _ => Err(ProviderError::Config(format!(
            "{label} must be an http URL"
        ))),
    }
}

/// Hard cap for a provider response body.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap for decoded dimensions.
pub const MAX_DIMENSIONS: usize = 3_072;
/// Preprocessing identity; changing the tokenizer/input shape requires a bump.
pub const PREPROCESSING: &str = "utf8-v1";

/// Sanitized, persistent provider identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIdentity {
    endpoint_hash: String,
    pub model: String,
    pub generation: u32,
    pub dimensions: usize,
    pub preprocessing: &'static str,
}

impl ProviderIdentity {
    /// Build an identity from configuration. The endpoint is hashed, never
    /// stored raw, so credentials cannot leak through identity strings.
    pub fn new(
        endpoint: &str,
        model: &str,
        generation: u32,
        dimensions: usize,
    ) -> Result<Self, ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::Config(
                "embedding model is required".to_string(),
            ));
        }
        if dimensions == 0 || dimensions > MAX_DIMENSIONS {
            return Err(ProviderError::Config(format!(
                "dimensions must be 1-{MAX_DIMENSIONS}"
            )));
        }
        let parsed = plaintext_endpoint(endpoint, "endpoint")?;
        if parsed.host_str().is_none() {
            return Err(ProviderError::Config("endpoint needs a host".to_string()));
        }
        let mut sanitized = format!(
            "{}://{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or_default().to_lowercase()
        );
        if let Some(port) = parsed.port() {
            sanitized.push_str(&format!(":{port}"));
        }
        sanitized.push_str(parsed.path().trim_end_matches('/'));
        let digest = hex_lower(Sha256::digest(sanitized.as_bytes()));
        Ok(Self {
            endpoint_hash: digest[..16].to_string(),
            model: model.trim().to_string(),
            generation,
            dimensions,
            preprocessing: PREPROCESSING,
        })
    }

    /// Stable identity string persisted beside vectors and intents.
    pub fn slug(&self) -> String {
        format!(
            "{}:{}:g{}:d{}:{}",
            self.endpoint_hash, self.model, self.generation, self.dimensions, self.preprocessing
        )
    }

    /// Short human-readable identity for Status (no endpoint material).
    pub fn display(&self) -> String {
        format!("{}#{}", self.model, self.endpoint_hash)
    }
}

/// Categorized provider failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    Config(String),
    Transient(String),
    Auth(String),
    ModelInvalid(String),
    Malformed(String),
    Dimensions(String),
    TooLarge,
}

impl ProviderError {
    pub fn category(&self) -> &'static str {
        match self {
            Self::Config(_) => "PROVIDER_CONFIG",
            Self::Transient(_) => "PROVIDER_OFFLINE",
            Self::Auth(_) => "PROVIDER_AUTH",
            Self::ModelInvalid(_) => "PROVIDER_MODEL_INVALID",
            Self::Malformed(_) => "PROVIDER_INVALID",
            Self::Dimensions(_) => "PROVIDER_DIMENSIONS",
            Self::TooLarge => "PROVIDER_INVALID",
        }
    }

    /// Only connection-level failures are retried automatically.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Transient(_))
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Config(message)
            | Self::Transient(message)
            | Self::Auth(message)
            | Self::ModelInvalid(message)
            | Self::Malformed(message)
            | Self::Dimensions(message) => message.as_str(),
            Self::TooLarge => "provider response exceeded the size cap",
        };
        write!(formatter, "{}: {message}", self.category())
    }
}

impl std::error::Error for ProviderError {}

/// Only the size cap is permanent. A connection that drops mid-body is as
/// transient as one that never opened.
fn body_error(error: Box<dyn std::error::Error + Send + Sync>) -> ProviderError {
    if error.is::<http_body_util::LengthLimitError>() {
        ProviderError::TooLarge
    } else {
        ProviderError::Transient(error.to_string())
    }
}

/// The Host header, which carries any port other than the scheme's default.
fn host_header(endpoint: &url::Url) -> String {
    let host = endpoint.host_str().unwrap_or("127.0.0.1");
    match endpoint.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingDatum>,
}

#[derive(Debug, Deserialize)]
struct EmbeddingDatum {
    embedding: Vec<f64>,
    index: usize,
}

/// OpenAI-compatible embeddings provider.
#[derive(Debug, Clone)]
pub struct EmbeddingProvider {
    identity: ProviderIdentity,
    endpoint: url::Url,
    timeout: Duration,
}

impl EmbeddingProvider {
    pub fn new(
        identity: ProviderIdentity,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let endpoint = plaintext_endpoint(endpoint, "endpoint")?;
        Ok(Self {
            identity,
            endpoint,
            timeout,
        })
    }

    pub fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    /// Whether the provider is a loopback endpoint. Remote endpoints require
    /// an explicit opt-in before any text is submitted.
    pub fn is_loopback(&self) -> bool {
        matches!(
            self.endpoint.host_str().unwrap_or_default(),
            "127.0.0.1" | "::1" | "localhost" | "[::1]"
        )
    }

    fn request_path(&self) -> String {
        let path = self.endpoint.path().trim_end_matches('/');
        format!("{path}/embeddings")
    }

    fn request_uri(&self) -> String {
        let host = self.endpoint.host_str().unwrap_or("127.0.0.1");
        match self.endpoint.port() {
            Some(port) => format!("http://{host}:{port}{}", self.request_path()),
            None => format!("http://{host}{}", self.request_path()),
        }
    }

    /// Embed a batch of inputs, validating every response field.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, ProviderError> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::to_vec(&serde_json::json!({
            "model": self.identity.model,
            "input": inputs,
            "encoding_format": "float",
        }))
        .map_err(|error| ProviderError::Malformed(error.to_string()))?;
        let request = Request::builder()
            .method("POST")
            .uri(self.request_uri())
            .header(hyper::header::HOST, host_header(&self.endpoint))
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| ProviderError::Malformed(error.to_string()))?;
        let work = async {
            let host = self.endpoint.host_str().unwrap_or("127.0.0.1");
            let port = self.endpoint.port_or_known_default().unwrap_or(80);
            let stream = TcpStream::connect((socket_host(host), port))
                .await
                .map_err(|error| ProviderError::Transient(error.to_string()))?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(|error| ProviderError::Transient(error.to_string()))?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let response = sender
                .send_request(request)
                .await
                .map_err(|error| ProviderError::Transient(error.to_string()))?;
            let status = response.status();
            let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(body_error)?;
            let bytes = collected.to_bytes();
            classify_status(status.as_u16(), &bytes)?;
            let parsed: EmbeddingResponse = serde_json::from_slice(&bytes)
                .map_err(|error| ProviderError::Malformed(format!("response JSON: {error}")))?;
            validate_batch(&parsed, inputs.len(), self.identity.dimensions)
        };
        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| ProviderError::Transient("provider request timed out".to_string()))?
    }
}

/// The address to hand to `TcpStream::connect`. A URL keeps the brackets around an IPv6
/// literal, but the socket layer takes the bare address; the HTTP authority keeps them.
fn socket_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
}

fn classify_status(status: u16, body: &[u8]) -> Result<(), ProviderError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(body).to_lowercase();
    match status {
        401 | 403 => Err(ProviderError::Auth(format!("provider returned {status}"))),
        404 => Err(ProviderError::ModelInvalid(format!(
            "provider endpoint or model not found ({status})"
        ))),
        429 => Err(ProviderError::Transient(
            "provider rate limited".to_string(),
        )),
        status if status >= 500 => Err(ProviderError::Transient(format!(
            "provider returned {status}"
        ))),
        400 if text.contains("model") => Err(ProviderError::ModelInvalid(
            "provider rejected the model".to_string(),
        )),
        _ => Err(ProviderError::Malformed(format!(
            "provider returned {status}: {}",
            text.chars().take(160).collect::<String>()
        ))),
    }
}

fn validate_batch(
    response: &EmbeddingResponse,
    expected_count: usize,
    dimensions: usize,
) -> Result<Vec<Vec<f32>>, ProviderError> {
    if response.data.len() != expected_count {
        return Err(ProviderError::Malformed(format!(
            "expected {expected_count} embeddings, received {}",
            response.data.len()
        )));
    }
    let mut slots: Vec<Option<&EmbeddingDatum>> = vec![None; expected_count];
    for datum in &response.data {
        if datum.index >= expected_count {
            return Err(ProviderError::Malformed(format!(
                "embedding index {} is out of range",
                datum.index
            )));
        }
        if slots[datum.index].is_some() {
            return Err(ProviderError::Malformed(format!(
                "duplicate embedding index {}",
                datum.index
            )));
        }
        slots[datum.index] = Some(datum);
    }
    let mut vectors = Vec::with_capacity(expected_count);
    for (position, slot) in slots.into_iter().enumerate() {
        let datum = slot.ok_or_else(|| {
            ProviderError::Malformed(format!("missing embedding index {position}"))
        })?;
        if datum.embedding.len() != dimensions {
            return Err(ProviderError::Dimensions(format!(
                "expected {dimensions} dimensions, received {}",
                datum.embedding.len()
            )));
        }
        let mut vector = Vec::with_capacity(dimensions);
        let mut squared_norm = 0.0f64;
        for value in &datum.embedding {
            if !value.is_finite() {
                return Err(ProviderError::Malformed(
                    "embedding contains a non-finite value".to_string(),
                ));
            }
            squared_norm += value * value;
            let narrowed = *value as f32;
            if !narrowed.is_finite() {
                return Err(ProviderError::Malformed(
                    "embedding value overflows float32".to_string(),
                ));
            }
            vector.push(narrowed);
        }
        if squared_norm <= 0.0 || !squared_norm.is_finite() {
            return Err(ProviderError::Malformed(
                "embedding has a zero or non-finite norm".to_string(),
            ));
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

/// Hard cap for a chat response text.
pub const MAX_CHAT_BYTES: usize = 256 * 1024;

/// OpenAI-compatible chat client for the optional analysis lane. It is only
/// constructed when analysis is explicitly enabled in configuration.
pub struct ChatProvider {
    endpoint: url::Url,
    model: String,
    api_key: Option<String>,
    timeout: Duration,
}

impl ChatProvider {
    pub fn new(
        endpoint: &str,
        model: &str,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let endpoint = plaintext_endpoint(endpoint, "analysis endpoint")?;
        Ok(Self {
            endpoint,
            model: model.to_string(),
            api_key,
            timeout,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether the endpoint is loopback. Remote endpoints require the
    /// explicit configuration that constructed this provider.
    pub fn is_loopback(&self) -> bool {
        matches!(
            self.endpoint.host_str().unwrap_or_default(),
            "127.0.0.1" | "::1" | "localhost" | "[::1]"
        )
    }

    /// Complete one bounded prompt and return the assistant text.
    pub async fn complete(&self, prompt: &str) -> Result<String, ProviderError> {
        if prompt.len() > MAX_CHAT_BYTES {
            return Err(ProviderError::Malformed(
                "analysis prompt exceeds the bounded size".to_string(),
            ));
        }
        let path = format!(
            "{}/chat/completions",
            self.endpoint.path().trim_end_matches('/')
        );
        let host = self.endpoint.host_str().unwrap_or("127.0.0.1");
        let uri = match self.endpoint.port() {
            Some(port) => format!("http://{host}:{port}{path}"),
            None => format!("http://{host}{path}"),
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "model": self.model,
            "temperature": 0,
            "messages": [
                { "role": "system", "content": "You answer only with the requested JSON object." },
                { "role": "user", "content": prompt },
            ],
        }))
        .map_err(|error| ProviderError::Malformed(error.to_string()))?;
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(hyper::header::HOST, host_header(&self.endpoint))
            .header(hyper::header::CONTENT_TYPE, "application/json");
        if let Some(api_key) = &self.api_key {
            builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {api_key}"));
        }
        let request = builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| ProviderError::Malformed(error.to_string()))?;
        let work = async {
            let port = self.endpoint.port_or_known_default().unwrap_or(80);
            let stream = TcpStream::connect((socket_host(host), port))
                .await
                .map_err(|error| ProviderError::Transient(error.to_string()))?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(|error| ProviderError::Transient(error.to_string()))?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let response = sender
                .send_request(request)
                .await
                .map_err(|error| ProviderError::Transient(error.to_string()))?;
            let status = response.status();
            let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(body_error)?;
            let bytes = collected.to_bytes();
            classify_status(status.as_u16(), &bytes)?;
            let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| ProviderError::Malformed(format!("response JSON: {error}")))?;
            let text = parsed["choices"][0]["message"]["content"]
                .as_str()
                .ok_or_else(|| {
                    ProviderError::Malformed("chat response has no assistant content".to_string())
                })?;
            Ok(text.to_string())
        };
        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| ProviderError::Transient("analysis request timed out".to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve(body: String, status: u16) -> (String, tokio::task::JoinHandle<()>) {
        serve_delayed(body, status, Duration::ZERO).await
    }

    async fn serve_delayed(
        body: String,
        status: u16,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 65_536];
                let _ = stream.read(&mut buffer).await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let response = format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}/v1", address.port()), handle)
    }

    #[test]
    fn ipv6_loopback_endpoints_keep_their_brackets_in_the_request_uri() {
        // url::Url::host_str keeps the brackets for IPv6 hosts; this pins that behavior.
        let endpoint = "http://[::1]:12434/v1";
        let provider = provider(endpoint);
        assert_eq!(provider.request_uri(), "http://[::1]:12434/v1/embeddings");
    }

    #[test]
    fn the_host_header_names_a_non_default_port() {
        let header = |endpoint: &str| host_header(&url::Url::parse(endpoint).expect("url"));
        assert_eq!(header("http://127.0.0.1:11434/v1"), "127.0.0.1:11434");
        assert_eq!(header("http://[::1]:11434/v1"), "[::1]:11434");
        assert_eq!(header("http://localhost/v1"), "localhost");
    }

    #[test]
    fn a_connection_lost_mid_response_can_be_retried() {
        let lost = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        assert!(body_error(Box::new(lost)).retryable());
    }

    #[test]
    fn socket_host_strips_only_the_ipv6_brackets() {
        assert_eq!(socket_host("[::1]"), "::1");
        assert_eq!(socket_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(socket_host("localhost"), "localhost");
    }

    fn provider(endpoint: &str) -> EmbeddingProvider {
        let identity = ProviderIdentity::new(endpoint, "test-model", 1, 3).expect("identity");
        EmbeddingProvider::new(identity, endpoint, Duration::from_secs(5)).expect("provider")
    }

    fn inputs() -> Vec<String> {
        vec!["alpha".to_string(), "beta".to_string()]
    }

    #[tokio::test]
    async fn maps_reordered_indices_back_to_inputs() {
        let (endpoint, _) = serve(
            r#"{"data":[{"index":1,"embedding":[0,1,0]},{"index":0,"embedding":[1,0,0]}]}"#
                .to_string(),
            200,
        )
        .await;
        let vectors = provider(&endpoint).embed(&inputs()).await.expect("embed");
        assert_eq!(vectors[0], vec![1.0, 0.0, 0.0]);
        assert_eq!(vectors[1], vec![0.0, 1.0, 0.0]);
    }

    #[tokio::test]
    async fn rejects_missing_duplicate_and_out_of_range_indices() {
        for body in [
            r#"{"data":[{"index":0,"embedding":[1,0,0]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1,0,0]},{"index":0,"embedding":[0,1,0]}]}"#,
            r#"{"data":[{"index":2,"embedding":[1,0,0]},{"index":0,"embedding":[0,1,0]}]}"#,
        ] {
            let (endpoint, _) = serve(body.to_string(), 200).await;
            let error = provider(&endpoint)
                .embed(&inputs())
                .await
                .expect_err("rejected");
            assert!(matches!(error, ProviderError::Malformed(_)), "{error}");
        }
    }

    #[tokio::test]
    async fn rejects_wrong_dimensions_nonfinite_and_zero_norm() {
        let cases = [
            (
                r#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":[0,1,0]}]}"#,
                "PROVIDER_DIMENSIONS",
            ),
            (
                r#"{"data":[{"index":0,"embedding":[1e999,0,0]},{"index":1,"embedding":[0,1,0]}]}"#,
                "PROVIDER_INVALID",
            ),
            (
                r#"{"data":[{"index":0,"embedding":[0,0,0]},{"index":1,"embedding":[0,1,0]}]}"#,
                "PROVIDER_INVALID",
            ),
        ];
        for (body, category) in cases {
            let (endpoint, _) = serve(body.to_string(), 200).await;
            let error = provider(&endpoint)
                .embed(&inputs())
                .await
                .expect_err("rejected");
            assert_eq!(error.category(), category, "{error}");
        }
    }

    #[tokio::test]
    async fn classifies_http_failures() {
        for (status, category) in [
            (401, "PROVIDER_AUTH"),
            (429, "PROVIDER_OFFLINE"),
            (500, "PROVIDER_OFFLINE"),
        ] {
            let (endpoint, _) = serve(r#"{"error":"nope"}"#.to_string(), status).await;
            let error = provider(&endpoint)
                .embed(&inputs())
                .await
                .expect_err("rejected");
            assert_eq!(error.category(), category, "{error}");
            assert_eq!(error.retryable(), status == 429 || status >= 500);
        }
        let (endpoint, _) = serve(r#"{"error":"model not found"}"#.to_string(), 404).await;
        let error = provider(&endpoint)
            .embed(&inputs())
            .await
            .expect_err("rejected");
        assert_eq!(error.category(), "PROVIDER_MODEL_INVALID");
    }

    #[tokio::test]
    async fn classifies_timeouts_as_transient() {
        let (endpoint, _) = serve_delayed(
            r#"{"data":[]}"#.to_string(),
            200,
            Duration::from_millis(300),
        )
        .await;
        let identity = ProviderIdentity::new(&endpoint, "test-model", 1, 3).expect("identity");
        let provider = EmbeddingProvider::new(identity, &endpoint, Duration::from_millis(50))
            .expect("provider");
        let error = provider.embed(&inputs()).await.expect_err("timeout");
        assert_eq!(error.category(), "PROVIDER_OFFLINE");
    }

    #[test]
    fn identity_hashes_the_endpoint_and_rejects_bad_config() {
        let identity = ProviderIdentity::new("http://user:secret@127.0.0.1:12434/v1", "m", 2, 768)
            .expect("identity");
        assert!(!identity.slug().contains("secret"));
        assert!(identity.slug().contains(":m:g2:d768:"));
        assert!(ProviderIdentity::new("http://127.0.0.1:1/v1", "", 1, 3).is_err());
        // https is refused rather than silently sent as plaintext.
        let https = ProviderIdentity::new("https://embeddings.example.com/v1", "m", 1, 3)
            .expect_err("https endpoints are refused");
        assert!(
            https.to_string().contains("https is not supported"),
            "{https}"
        );
        assert!(ProviderIdentity::new("http://127.0.0.1:1/v1", "m", 1, 0).is_err());
        assert!(ProviderIdentity::new("ftp://127.0.0.1/v1", "m", 1, 3).is_err());
    }
}
