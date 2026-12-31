// SPDX-License-Identifier: Apache-2.0
//! The native HTTP transport behind the injected `fetch`.
//!
//! The webview never holds the session token: every API request and upload is a
//! `native_transport` command whose body this module sends with the shell's own HTTP
//! client (the `reqwest` bundled by `tauri-plugin-http`). The bearer is attached here, from
//! the token store, and only when the request asks for the session AND its origin is the
//! shell's API origin; a `"session"` request to any other origin is refused before it leaves
//! the process.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use base64::Engine as _;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::Url;
use tauri_plugin_http::reqwest;
use tokio::sync::oneshot;

/// The message a command returns when a request was cancelled by its caller.
pub const ABORTED_MESSAGE: &str = "Aborted";

/// How much of a request body is handed to the HTTP client per poll.
const CHUNK_SIZE: usize = 64 * 1024;

/// Who may see the shell's session bearer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
	/// Attach `Authorization: Bearer <token>` when the target is the API origin.
	Session,
	/// Never attach the bearer (presigned storage URLs).
	None,
}

/// One part of a multipart form body.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FormEntry {
	Field {
		name: String,
		value: String,
	},
	File {
		name: String,
		filename: String,
		content_type: String,
		/// Standard base64 of the file's bytes (the webview encodes them for IPC).
		data: String,
	},
}

/// The body of a transport request, as the injected runtime sends it over IPC.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TransportBody {
	Text {
		text: String,
	},
	Bytes {
		/// Standard base64 of the bytes (the webview encodes them for IPC).
		data: String,
	},
	Form {
		entries: Vec<FormEntry>,
	},
}

/// One request handed to the shell transport.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportRequest {
	/// Caller-chosen identifier used to cancel this request.
	pub id: u32,
	pub method: String,
	pub url: String,
	#[serde(default)]
	pub headers: BTreeMap<String, String>,
	pub auth: AuthMode,
	#[serde(default)]
	pub body: Option<TransportBody>,
}

/// Upload progress in bytes, sent over the command's channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadProgress {
	pub loaded: u64,
	pub total: Option<u64>,
}

/// One HTTP answer, whatever its status.
#[derive(Debug, Default)]
pub struct TransportResponse {
	pub status: u16,
	pub status_text: String,
	pub headers: Vec<(String, String)>,
	pub body: Vec<u8>,
}

#[cfg(test)]
impl TransportResponse {
	/// The first value of a header, matched case-insensitively.
	pub fn header(&self, name: &str) -> Option<&str> {
		self.headers
			.iter()
			.find(|(header, _)| header.eq_ignore_ascii_case(name))
			.map(|(_, value)| value.as_str())
	}
}

/// Why a transport request did not produce an HTTP answer.
#[derive(Debug, PartialEq, Eq)]
pub enum TransportError {
	Aborted,
	Refused(String),
	Invalid(String),
	Network(String),
}

impl std::fmt::Display for TransportError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			TransportError::Aborted => f.write_str(ABORTED_MESSAGE),
			TransportError::Refused(message)
			| TransportError::Invalid(message)
			| TransportError::Network(message) => f.write_str(message),
		}
	}
}

impl std::error::Error for TransportError {}

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
	CLIENT.get_or_init(reqwest::Client::new)
}

/// Whether a request may carry the session bearer at all.
///
/// `"session"` is accepted only for the API origin; any other origin is refused rather than
/// sent with the bearer or silently without it.
pub fn should_attach_bearer(
	auth: AuthMode,
	url: &str,
	api_base: &str,
) -> Result<bool, TransportError> {
	let target = Url::parse(url)
		.map_err(|error| TransportError::Invalid(format!("Invalid request URL: {error}")))?;
	if target.scheme() != "http" && target.scheme() != "https" {
		return Err(TransportError::Invalid(
			"Only http and https requests are supported.".into(),
		));
	}
	match auth {
		AuthMode::None => Ok(false),
		AuthMode::Session => {
			let base = Url::parse(api_base)
				.map_err(|error| TransportError::Invalid(format!("Invalid API origin: {error}")))?;
			if target.origin() != base.origin() {
				return Err(TransportError::Refused(
					"The shell will not send its session to another origin.".into(),
				));
			}
			Ok(true)
		}
	}
}

/// The `Authorization` header value for a request, if one may be attached.
pub fn authorization_header(
	auth: AuthMode,
	url: &str,
	api_base: &str,
	token: Option<&str>,
) -> Result<Option<String>, TransportError> {
	let attach = should_attach_bearer(auth, url, api_base)?;
	Ok(match (attach, token) {
		(true, Some(token)) if !token.is_empty() => Some(format!("Bearer {token}")),
		_ => None,
	})
}

fn decode_base64(data: &str) -> Result<Vec<u8>, TransportError> {
	base64::engine::general_purpose::STANDARD
		.decode(data)
		.map_err(|_| TransportError::Invalid("The request body is not valid base64.".into()))
}

/// Escape a form-field name or filename so it cannot break its header line.
fn escape_multipart_value(value: &str) -> String {
	value
		.replace('"', "%22")
		.replace('\r', "%0D")
		.replace('\n', "%0A")
}

fn sanitize_header_value(value: &str) -> String {
	value
		.chars()
		.filter(|character| !character.is_control())
		.collect()
}

enum DecodedEntry {
	Field {
		name: String,
		value: String,
	},
	File {
		name: String,
		filename: String,
		content_type: String,
		bytes: Vec<u8>,
	},
}

fn decode_entries(entries: Vec<FormEntry>) -> Result<Vec<DecodedEntry>, TransportError> {
	let mut decoded = Vec::with_capacity(entries.len());
	for entry in entries {
		match entry {
			FormEntry::Field { name, value } => {
				decoded.push(DecodedEntry::Field { name, value });
			}
			FormEntry::File {
				name,
				filename,
				content_type,
				data,
			} => {
				decoded.push(DecodedEntry::File {
					name,
					filename,
					content_type,
					bytes: decode_base64(&data)?,
				});
			}
		}
	}
	Ok(decoded)
}

fn multipart_header(
	boundary: &str,
	name: &str,
	filename: Option<&str>,
	content_type: Option<&str>,
) -> Vec<u8> {
	let mut header = format!("--{boundary}\r\n");
	header.push_str(&format!(
		"Content-Disposition: form-data; name=\"{}\"",
		escape_multipart_value(name)
	));
	if let Some(filename) = filename {
		header.push_str(&format!(
			"; filename=\"{}\"",
			escape_multipart_value(filename)
		));
	}
	header.push_str("\r\n");
	if let Some(content_type) = content_type {
		header.push_str(&format!(
			"Content-Type: {}\r\n",
			sanitize_header_value(content_type)
		));
	}
	header.push_str("\r\n");
	header.into_bytes()
}

fn multipart_parts(entries: Vec<DecodedEntry>, boundary: &str) -> Vec<Vec<u8>> {
	let mut parts = Vec::new();
	for entry in entries {
		match entry {
			DecodedEntry::Field { name, value } => {
				parts.push(multipart_header(boundary, &name, None, None));
				parts.push(value.into_bytes());
				parts.push(b"\r\n".to_vec());
			}
			DecodedEntry::File {
				name,
				filename,
				content_type,
				bytes,
			} => {
				parts.push(multipart_header(
					boundary,
					&name,
					Some(&filename),
					Some(&content_type),
				));
				parts.push(bytes);
				parts.push(b"\r\n".to_vec());
			}
		}
	}
	parts.push(format!("--{boundary}--\r\n").into_bytes());
	parts
}

/// Encode a form as `multipart/form-data` with the given boundary. The tests call this with
/// a fixed boundary; requests use a random one through the same part builder.
#[cfg(test)]
pub fn encode_multipart(
	entries: Vec<FormEntry>,
	boundary: &str,
) -> Result<Vec<u8>, TransportError> {
	let decoded = decode_entries(entries)?;
	Ok(multipart_parts(decoded, boundary).concat())
}

fn random_boundary() -> String {
	let mut bytes = [0u8; 16];
	getrandom::getrandom(&mut bytes).expect("system RNG unavailable");
	let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
	format!("----AnthersBoundary{hex}")
}

struct BodyPlan {
	parts: Vec<Vec<u8>>,
	total: u64,
	content_type: Option<String>,
}

impl BodyPlan {
	fn empty() -> Self {
		Self {
			parts: Vec::new(),
			total: 0,
			content_type: None,
		}
	}
}

fn plan_body(body: TransportBody) -> Result<BodyPlan, TransportError> {
	match body {
		TransportBody::Text { text } => {
			let bytes = text.into_bytes();
			let total = bytes.len() as u64;
			Ok(BodyPlan {
				parts: vec![bytes],
				total,
				content_type: None,
			})
		}
		TransportBody::Bytes { data } => {
			let bytes = decode_base64(&data)?;
			let total = bytes.len() as u64;
			Ok(BodyPlan {
				parts: vec![bytes],
				total,
				content_type: None,
			})
		}
		TransportBody::Form { entries } => {
			let decoded = decode_entries(entries)?;
			let boundary = random_boundary();
			let parts = multipart_parts(decoded, &boundary);
			let total = parts.iter().map(|part| part.len() as u64).sum();
			Ok(BodyPlan {
				parts,
				total,
				content_type: Some(format!("multipart/form-data; boundary={boundary}")),
			})
		}
	}
}

struct ChunkState {
	parts: std::vec::IntoIter<Vec<u8>>,
	current: Vec<u8>,
	offset: usize,
	loaded: u64,
	total: u64,
	progress: Option<Channel<UploadProgress>>,
}

impl ChunkState {
	fn next_chunk(&mut self) -> Option<Vec<u8>> {
		loop {
			if self.offset < self.current.len() {
				let end = (self.offset + CHUNK_SIZE).min(self.current.len());
				let chunk = self.current[self.offset..end].to_vec();
				self.offset = end;
				return Some(chunk);
			}
			self.current = self.parts.next()?;
			self.offset = 0;
		}
	}
}

fn chunk_stream(
	plan: BodyPlan,
	progress: Option<Channel<UploadProgress>>,
) -> impl Stream<Item = Result<Vec<u8>, std::io::Error>> + Send + 'static {
	let state = ChunkState {
		parts: plan.parts.into_iter(),
		current: Vec::new(),
		offset: 0,
		loaded: 0,
		total: plan.total,
		progress,
	};
	stream::unfold(state, |mut state| async move {
		let chunk = state.next_chunk()?;
		state.loaded += chunk.len() as u64;
		if let Some(progress) = &state.progress {
			let _ = progress.send(UploadProgress {
				loaded: state.loaded,
				total: Some(state.total),
			});
		}
		Some((Ok(chunk), state))
	})
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResponseMeta<'a> {
	status: u16,
	status_text: &'a str,
	headers: BTreeMap<String, String>,
}

/// Encode a response for IPC: a 4-byte big-endian metadata length, the metadata JSON, then
/// the raw body bytes.
pub fn encode_ipc_response(response: &TransportResponse) -> Result<Vec<u8>, String> {
	let mut headers: BTreeMap<String, String> = BTreeMap::new();
	for (name, value) in &response.headers {
		headers
			.entry(name.to_ascii_lowercase())
			.and_modify(|existing| {
				existing.push_str(", ");
				existing.push_str(value);
			})
			.or_insert_with(|| value.clone());
	}
	let meta = serde_json::to_vec(&ResponseMeta {
		status: response.status,
		status_text: &response.status_text,
		headers,
	})
	.map_err(|error| format!("Could not encode the response metadata: {error}"))?;
	let meta_len =
		u32::try_from(meta.len()).map_err(|_| "The response metadata is too large.".to_string())?;
	let mut encoded = Vec::with_capacity(4 + meta.len() + response.body.len());
	encoded.extend_from_slice(&meta_len.to_be_bytes());
	encoded.extend_from_slice(&meta);
	encoded.extend_from_slice(&response.body);
	Ok(encoded)
}

async fn cancelled(receiver: &mut oneshot::Receiver<()>) {
	if receiver.await.is_err() {
		// The sender was dropped without cancelling; never fire.
		std::future::pending::<()>().await;
	}
}

async fn with_cancel<F, T>(
	cancel: &mut Option<oneshot::Receiver<()>>,
	future: F,
) -> Result<T, TransportError>
where
	F: std::future::Future<Output = Result<T, TransportError>>,
{
	match cancel {
		Some(receiver) => {
			tokio::select! {
				result = future => result,
				_ = cancelled(receiver) => Err(TransportError::Aborted),
			}
		}
		None => future.await,
	}
}

/// Perform one HTTP request natively.
pub async fn execute(
	mut request: TransportRequest,
	api_base: &str,
	token: Option<&str>,
	mut cancel: Option<oneshot::Receiver<()>>,
	progress: Option<Channel<UploadProgress>>,
) -> Result<TransportResponse, TransportError> {
	let authorization = authorization_header(request.auth, &request.url, api_base, token)?;
	let method = reqwest::Method::from_bytes(request.method.as_bytes())
		.map_err(|_| TransportError::Invalid(format!("Invalid HTTP method: {}", request.method)))?;
	let has_body = request.body.is_some();
	let plan = match request.body.take() {
		Some(body) => plan_body(body)?,
		None => BodyPlan::empty(),
	};
	let form_content_type = plan.content_type.clone();

	let mut builder = http_client().request(method, &request.url);
	for (name, value) in &request.headers {
		if name.eq_ignore_ascii_case("authorization")
			|| name.eq_ignore_ascii_case("content-length")
			|| (form_content_type.is_some() && name.eq_ignore_ascii_case("content-type"))
		{
			continue;
		}
		let header_name =
			reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
				TransportError::Invalid(format!("Invalid request header name: {error}"))
			})?;
		let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
			TransportError::Invalid(format!("Invalid request header value: {error}"))
		})?;
		builder = builder.header(header_name, header_value);
	}
	if let Some(content_type) = form_content_type {
		builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
	}
	if let Some(authorization) = authorization {
		builder = builder.header(reqwest::header::AUTHORIZATION, authorization);
	}
	if has_body {
		builder = builder.header(reqwest::header::CONTENT_LENGTH, plan.total.to_string());
		builder = builder.body(reqwest::Body::wrap_stream(chunk_stream(plan, progress)));
	}

	let response = with_cancel(&mut cancel, async {
		builder.send().await.map_err(|error| {
			TransportError::Network(format!("Could not complete the request: {error}"))
		})
	})
	.await?;

	let status = response.status();
	let status_text = status.canonical_reason().unwrap_or("").to_string();
	let headers = response
		.headers()
		.iter()
		.map(|(name, value)| {
			(
				name.as_str().to_string(),
				value.to_str().unwrap_or("").to_string(),
			)
		})
		.collect::<Vec<_>>();

	let body = with_cancel(&mut cancel, async {
		response
			.bytes()
			.await
			.map(|bytes| bytes.to_vec())
			.map_err(|error| {
				TransportError::Network(format!("Could not read the response: {error}"))
			})
	})
	.await?;

	Ok(TransportResponse {
		status: status.as_u16(),
		status_text,
		headers,
		body,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{Arc, Mutex};
	use std::time::Duration;
	use tauri::ipc::InvokeResponseBody;
	use tokio::sync::oneshot;

	fn request(auth: AuthMode, url: String) -> TransportRequest {
		TransportRequest {
			id: 1,
			method: "GET".into(),
			url,
			headers: BTreeMap::new(),
			auth,
			body: None,
		}
	}

	#[test]
	fn session_auth_attaches_the_bearer_to_the_api_origin() {
		let base = "https://anthers.org";
		let token = Some("FAKE-session-token");
		assert_eq!(
			authorization_header(
				AuthMode::Session,
				"https://anthers.org/api/auth/me?x=1",
				base,
				token
			)
			.expect("same origin")
			.as_deref(),
			Some("Bearer FAKE-session-token")
		);
		// The default port names the same origin.
		assert_eq!(
			authorization_header(
				AuthMode::Session,
				"https://anthers.org:443/api/auth/me",
				base,
				token
			)
			.expect("same origin with default port")
			.as_deref(),
			Some("Bearer FAKE-session-token")
		);
		// A signed-out shell sends no header; the server answers 401.
		assert_eq!(
			authorization_header(
				AuthMode::Session,
				"https://anthers.org/api/auth/me",
				base,
				None
			)
			.expect("same origin without a token"),
			None
		);
	}

	#[test]
	fn anonymous_auth_never_attaches_the_bearer() {
		let base = "https://anthers.org";
		let token = Some("FAKE-session-token");
		assert_eq!(
			authorization_header(AuthMode::None, "https://anthers.org/api/x", base, token)
				.expect("API origin without session auth"),
			None
		);
		assert_eq!(
			authorization_header(
				AuthMode::None,
				"https://bucket.r2.cloudflarestorage.com/part",
				base,
				token
			)
			.expect("storage origin"),
			None
		);
	}

	#[test]
	fn session_auth_to_a_foreign_origin_is_refused() {
		let base = "https://anthers.org";
		let token = Some("FAKE-session-token");
		assert!(matches!(
			authorization_header(
				AuthMode::Session,
				"https://bucket.r2.cloudflarestorage.com/part",
				base,
				token
			),
			Err(TransportError::Refused(_))
		));
		assert!(matches!(
			authorization_header(AuthMode::Session, "http://anthers.org/api/x", base, token),
			Err(TransportError::Refused(_))
		));
		assert!(matches!(
			authorization_header(
				AuthMode::Session,
				"https://api.anthers.org/api/x",
				base,
				token
			),
			Err(TransportError::Refused(_))
		));
	}

	#[test]
	fn a_form_body_is_encoded_as_multipart_with_its_own_boundary() {
		let entries = vec![
			FormEntry::Field {
				name: "mediaType".into(),
				value: "video".into(),
			},
			FormEntry::File {
				name: "file".into(),
				filename: "clip.txt".into(),
				content_type: "text/plain".into(),
				data: base64::engine::general_purpose::STANDARD.encode(b"hello bytes"),
			},
		];
		let encoded = encode_multipart(entries, "TEST-BOUNDARY").expect("valid form");
		let expected = concat!(
			"--TEST-BOUNDARY\r\n",
			"Content-Disposition: form-data; name=\"mediaType\"\r\n",
			"\r\n",
			"video\r\n",
			"--TEST-BOUNDARY\r\n",
			"Content-Disposition: form-data; name=\"file\"; filename=\"clip.txt\"\r\n",
			"Content-Type: text/plain\r\n",
			"\r\n",
			"hello bytes\r\n",
			"--TEST-BOUNDARY--\r\n",
		);
		assert_eq!(encoded, expected.as_bytes());
	}

	#[test]
	fn multipart_header_values_cannot_inject_lines() {
		let entries = vec![FormEntry::Field {
			name: "we\"ird\r\nname".into(),
			value: "value".into(),
		}];
		let encoded =
			String::from_utf8(encode_multipart(entries, "B").expect("valid form")).unwrap();
		assert!(encoded.contains("name=\"we%22ird%0D%0Aname\""));
		assert_eq!(
			encoded
				.lines()
				.filter(|line| line.starts_with("Content-Disposition:"))
				.count(),
			1
		);
	}

	#[test]
	fn a_response_encodes_its_metadata_and_body_for_ipc() {
		let response = TransportResponse {
			status: 200,
			status_text: "OK".into(),
			headers: vec![("content-type".into(), "application/json".into())],
			body: b"{\"ok\":true}".to_vec(),
		};
		let encoded = encode_ipc_response(&response).expect("encodable response");
		let meta_len =
			u32::from_be_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]) as usize;
		let meta: serde_json::Value =
			serde_json::from_slice(&encoded[4..4 + meta_len]).expect("metadata JSON");
		assert_eq!(meta["status"], 200);
		assert_eq!(meta["statusText"], "OK");
		assert_eq!(meta["headers"]["content-type"], "application/json");
		assert_eq!(&encoded[4 + meta_len..], b"{\"ok\":true}");
	}

	fn find_header_end(buf: &[u8]) -> Option<usize> {
		buf.windows(4)
			.position(|window| window == b"\r\n\r\n")
			.map(|position| position + 4)
	}

	struct CapturedRequest {
		head: String,
		body: Vec<u8>,
	}

	async fn read_request(stream: &mut tokio::net::TcpStream) -> CapturedRequest {
		use tokio::io::AsyncReadExt;
		let mut buf = Vec::new();
		let mut chunk = [0u8; 4096];
		let header_end = loop {
			let read = stream.read(&mut chunk).await.expect("read request");
			assert!(read > 0, "connection closed before request headers");
			buf.extend_from_slice(&chunk[..read]);
			if let Some(end) = find_header_end(&buf) {
				break end;
			}
		};
		let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
		let content_length = head
			.lines()
			.find_map(|line| {
				let (name, value) = line.split_once(':')?;
				if name.eq_ignore_ascii_case("content-length") {
					value.trim().parse::<usize>().ok()
				} else {
					None
				}
			})
			.unwrap_or(0);
		let mut body = buf[header_end..].to_vec();
		while body.len() < content_length {
			let read = stream.read(&mut chunk).await.expect("read body");
			if read == 0 {
				break;
			}
			body.extend_from_slice(&chunk[..read]);
		}
		body.truncate(content_length);
		CapturedRequest { head, body }
	}

	fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
		let mut out = format!("HTTP/1.1 {status}\r\n");
		for (name, value) in headers {
			out.push_str(&format!("{name}: {value}\r\n"));
		}
		out.push_str(&format!(
			"Content-Length: {}\r\nConnection: close\r\n\r\n",
			body.len()
		));
		let mut bytes = out.into_bytes();
		bytes.extend_from_slice(body);
		bytes
	}

	async fn spawn_server<F>(respond: F) -> (String, tokio::task::JoinHandle<CapturedRequest>)
	where
		F: FnOnce(&CapturedRequest) -> Vec<u8> + Send + 'static,
	{
		use tokio::io::AsyncWriteExt;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
			.await
			.expect("bind test server");
		let address = listener.local_addr().expect("server address");
		let handle = tokio::spawn(async move {
			let (mut stream, _) = listener.accept().await.expect("accept");
			let request = read_request(&mut stream).await;
			let response = respond(&request);
			stream.write_all(&response).await.expect("write response");
			let _ = stream.shutdown().await;
			request
		});
		(format!("http://{address}"), handle)
	}

	async fn spawn_hanging_server() -> (String, oneshot::Sender<()>) {
		use tokio::io::AsyncReadExt;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
			.await
			.expect("bind test server");
		let address = listener.local_addr().expect("server address");
		let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
		tokio::spawn(async move {
			let (mut stream, _) = listener.accept().await.expect("accept");
			let mut buf = [0u8; 4096];
			let _ = stream.read(&mut buf).await;
			let _ = (&mut stop_rx).await;
		});
		(format!("http://{address}"), stop_tx)
	}

	#[tokio::test]
	async fn an_http_error_status_resolves_with_its_body_and_headers() {
		let body = b"{\"error\":\"missing\"}";
		let (base, handle) = spawn_server(|_| {
			http_response(
				"404 Not Found",
				&[("Content-Type", "application/json")],
				b"{\"error\":\"missing\"}",
			)
		})
		.await;
		let response = execute(
			request(AuthMode::None, format!("{base}/api/items/1")),
			&base,
			None,
			None,
			None,
		)
		.await
		.expect("a 404 must resolve, not reject");
		assert_eq!(response.status, 404);
		assert_eq!(response.body, body.to_vec());
		assert_eq!(response.header("content-type"), Some("application/json"));
		assert!(response.status_text.contains("Not Found"));
		let captured = handle.await.expect("server task");
		assert!(captured.head.starts_with("GET /api/items/1 HTTP/1.1"));
	}

	#[tokio::test]
	async fn the_transport_attaches_the_bearer_for_a_session_request_and_not_for_an_anonymous_one()
	{
		let (base, handle) = spawn_server(|_| http_response("200 OK", &[], b"ok")).await;
		let response = execute(
			request(AuthMode::Session, format!("{base}/api/auth/me")),
			&base,
			Some("FAKE-session-token"),
			None,
			None,
		)
		.await
		.expect("session request");
		assert_eq!(response.status, 200);
		let captured = handle.await.expect("server task");
		assert!(
			captured
				.head
				.to_ascii_lowercase()
				.contains("authorization: bearer fake-session-token"),
			"the bearer reaches the API origin: {}",
			captured.head
		);

		let (base, handle) = spawn_server(|_| http_response("200 OK", &[], b"ok")).await;
		execute(
			request(
				AuthMode::None,
				format!("{base}/api/content/media-upload/part"),
			),
			&base,
			Some("FAKE-session-token"),
			None,
			None,
		)
		.await
		.expect("anonymous request");
		let captured = handle.await.expect("server task");
		assert!(
			!captured.head.to_ascii_lowercase().contains("authorization"),
			"an anonymous request never carries the bearer: {}",
			captured.head
		);
	}

	#[tokio::test]
	async fn a_form_request_sends_a_multipart_body_and_content_type() {
		let (base, handle) = spawn_server(|_| http_response("201 Created", &[], b"{}")).await;
		let entries = vec![
			FormEntry::Field {
				name: "mediaType".into(),
				value: "video".into(),
			},
			FormEntry::File {
				name: "file".into(),
				filename: "clip.txt".into(),
				content_type: "text/plain".into(),
				data: base64::engine::general_purpose::STANDARD.encode(b"hello bytes"),
			},
		];
		let mut request = request(
			AuthMode::Session,
			format!("{base}/api/content/media-upload/direct"),
		);
		request.method = "POST".into();
		request.body = Some(TransportBody::Form { entries });
		let response = execute(request, &base, Some("FAKE-session-token"), None, None)
			.await
			.expect("form request");
		assert_eq!(response.status, 201);
		let captured = handle.await.expect("server task");
		let boundary = captured
			.head
			.lines()
			.find_map(|line| {
				let (name, value) = line.split_once(':')?;
				if name.trim().eq_ignore_ascii_case("content-type") {
					value
						.trim()
						.strip_prefix("multipart/form-data; boundary=")
						.map(str::to_string)
				} else {
					None
				}
			})
			.expect("multipart content-type with a boundary");
		assert!(!boundary.is_empty());
		let body = String::from_utf8(captured.body).expect("UTF-8 multipart body");
		assert!(
			body.starts_with(&format!("--{boundary}\r\n")),
			"unexpected multipart body for boundary {boundary:?}: {body:?}"
		);
		assert!(body.contains("name=\"mediaType\"\r\n\r\nvideo\r\n"));
		assert!(body.contains(
			"name=\"file\"; filename=\"clip.txt\"\r\nContent-Type: text/plain\r\n\r\nhello bytes\r\n"
		));
		assert!(body.ends_with(&format!("--{boundary}--\r\n")));
	}

	#[tokio::test]
	async fn upload_progress_reports_bytes_as_the_body_streams() {
		let (base, handle) = spawn_server(|_| http_response("200 OK", &[], b"ok")).await;
		let events: Arc<Mutex<Vec<UploadProgress>>> = Arc::new(Mutex::new(Vec::new()));
		let channel = {
			let events = events.clone();
			Channel::new(move |body| {
				if let InvokeResponseBody::Json(json) = body {
					let progress: UploadProgress =
						serde_json::from_str(&json).expect("progress payload");
					events.lock().unwrap().push(progress);
				}
				Ok(())
			})
		};
		let payload = vec![b'x'; 200 * 1024];
		let mut request = request(AuthMode::None, format!("{base}/api/upload"));
		request.method = "POST".into();
		request.body = Some(TransportBody::Bytes {
			data: base64::engine::general_purpose::STANDARD.encode(&payload),
		});
		let response = execute(
			request,
			&base,
			Some("FAKE-session-token"),
			None,
			Some(channel),
		)
		.await
		.expect("upload request");
		assert_eq!(response.status, 200);
		let captured = handle.await.expect("server task");
		assert_eq!(captured.body, payload);
		let events = events.lock().unwrap();
		assert!(
			events.len() >= 2,
			"progress should arrive in more than one step"
		);
		assert_eq!(events.last().unwrap().loaded, payload.len() as u64);
		assert_eq!(events.last().unwrap().total, Some(payload.len() as u64));
		assert!(events
			.windows(2)
			.all(|pair| pair[1].loaded > pair[0].loaded));
	}

	#[tokio::test]
	async fn an_abort_cancels_the_request_in_flight() {
		let (base, _stop) = spawn_hanging_server().await;
		let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
		let url = format!("{base}/api/slow");
		let api_base = base.clone();
		let task = tokio::spawn(async move {
			execute(
				request(AuthMode::Session, url),
				&api_base,
				Some("FAKE-session-token"),
				Some(cancel_rx),
				None,
			)
			.await
		});
		tokio::time::sleep(Duration::from_millis(150)).await;
		let _ = cancel_tx.send(());
		let result = tokio::time::timeout(Duration::from_secs(5), task)
			.await
			.expect("the abort did not cancel the request in time")
			.expect("the request task panicked");
		assert!(matches!(result, Err(TransportError::Aborted)));
	}
}
