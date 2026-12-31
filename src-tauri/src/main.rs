// SPDX-License-Identifier: Apache-2.0
// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Anthers — the desktop shell around the whole Anthers app.
//!
//! It bundles the SAME built web app the browser serves, so the whole platform is
//! in the window — reading, watching and creating. This is a third consumer of
//! `@anthers/web-shared`, not a fork. What the shell adds is the things a browser
//! tab cannot do: a session that survives without cookies, a real window, a
//! custom-scheme deep link, and a silent whole-app updater. Everything else inside
//! it is the web experience, unchanged — that one-to-one shape is the shell's
//! contract, and `tauri.conf.json`'s `externalBin` must stay absent.
//!
//! ## Why the window is not just pointed at anthers.org
//!
//! `invoke` is unavailable to remote documents, so native capability would mean
//! opening the IPC boundary to a page served over the internet — an XSS on the site
//! would then reach filesystem and process spawn on every user's machine. The SPA
//! is bundled instead, which costs the auth work below. The README's auth section
//! carries the whole design.
//!
//! ## Auth
//!
//! Serving from `tauri://localhost` means no session cookie is ever sent, so the app
//! carries an `Authorization: Bearer` token instead. Signing in happens in the person's
//! browser, at whichever server holds their identity: the app enrols, opens the authorize
//! page in the system browser, the person confirms there, and a one-time code comes back
//! over the `anthers://` scheme. PKCE binds the two halves — the verifier never leaves
//! this process, so another local app that hijacks the scheme and steals a callback code
//! cannot redeem it. The same handoff carries a publishing grant: `begin_sign_in` takes a
//! purpose, and `purpose=publish` asks the authorize page for the account the app already
//! holds; the callback mints the same one-time code, and `await_sign_in` redeems it.
//!
//! ## How the webview learns any of this
//!
//! `initialization_script` runs before any app JS, defining
//! `globalThis.__ANTHERS_NATIVE__` = `{ platform: "desktop", apiBaseUrl, fetch, clearSession }`
//! (also aliased as `__ANTHERS_DESKTOP__`) — the seam `nativeRuntime()` in
//! `@anthers/web-shared` reads. The session token is never part of that runtime and never
//! enters JavaScript: there is no `getToken` or `setToken`. `fetch` forwards every API
//! request and upload to the `native_transport` command, which sends it from Rust through
//! `tauri-plugin-http`, attaches the bearer itself only when the target origin is the API
//! origin, refuses a `"session"` request to any other origin, and reports upload progress
//! over a channel. `clearSession` forgets the shell's stored credential on sign-out.

mod token;
mod transport;
mod updates;

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, Url};
use tauri_plugin_deep_link::DeepLinkExt;

use crate::token::{Persistence, TokenStore};

/// The API origin this build talks to. Override at build time for a staging host:
/// `ANTHERS_API_BASE=https://staging.example.org bunx tauri build`.
fn api_base_url() -> String {
	option_env!("ANTHERS_API_BASE")
		.map(str::to_string)
		.unwrap_or_else(|| {
			// Debug builds target the local dev API so `bunx tauri dev` works against
			// `make dev` with no configuration.
			if cfg!(debug_assertions) {
				"http://localhost:8000".to_string()
			} else {
				"https://anthers.org".to_string()
			}
		})
}

/// The CONSUMER SITE's origin — where the authorize page lives.
///
/// Deliberately separate from `api_base_url()`. In production they are the same apex
/// origin, which makes it tempting to reuse one value; in dev they are NOT (the SPA is
/// on :3000, the API on :8000), so building the authorize URL from the API base opens
/// `localhost:8000/desktop/authorize` — a route the API does not serve. That is a
/// dev-only 404, i.e. broken in exactly the environment this gets tested in.
fn web_base_url() -> String {
	option_env!("ANTHERS_WEB_BASE")
		.map(str::to_string)
		.unwrap_or_else(|| {
			if cfg!(debug_assertions) {
				"http://localhost:3000".to_string()
			} else {
				"https://anthers.org".to_string()
			}
		})
}

/// One enrolment in flight: the PKCE verifier that redeems its code, and the challenge the
/// server and the browser page know it by. The verifier never leaves this process — that is
/// precisely what makes a stolen callback code useless. One handoff is in flight at a time,
/// and starting another simply replaces it.
#[derive(Clone)]
struct Pending {
	verifier: String,
	challenge: String,
}

#[derive(Default)]
struct PendingEnrollment(Mutex<Option<Pending>>);

/// A callback code that arrived before the webview was listening (cold start, or the
/// link that launched the app). The webview pulls it once on boot.
#[derive(Default)]
struct PendingCode(Mutex<Option<String>>);

/// What the app knows at boot: the API it talks to. The session stays in the shell — the
/// token is never returned here.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionState {
	api_base_url: String,
}

/// POST a JSON body using the http plugin's bundled reqwest.
///
/// Serialized by hand rather than via `.json()`, because the plugin does not enable
/// reqwest's `json` feature and declaring our own `reqwest` alongside it would risk a
/// second, version-skewed copy of the whole stack for one convenience method.
async fn post_json(
	url: &str,
	body: &serde_json::Value,
	token: Option<&str>,
) -> Result<tauri_plugin_http::reqwest::Response, String> {
	let mut request = tauri_plugin_http::reqwest::Client::new()
		.post(url)
		.header("Content-Type", "application/json");
	if let Some(token) = token {
		request = request.header("Authorization", format!("Bearer {token}"));
	}
	request
		.body(body.to_string())
		.send()
		.await
		.map_err(|e| format!("Could not reach Anthers: {e}"))
}

/// GET a URL using the same bundled reqwest client, for the enrollment poll.
async fn get_json(url: &str) -> Result<tauri_plugin_http::reqwest::Response, String> {
	tauri_plugin_http::reqwest::Client::new()
		.get(url)
		.send()
		.await
		.map_err(|e| format!("Could not reach Anthers: {e}"))
}

/// Cryptographically random 64-char hex, matching the server's token shape.
fn random_hex() -> String {
	let mut bytes = [0u8; 32];
	getrandom::getrandom(&mut bytes).expect("system RNG unavailable");
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(input: &str) -> String {
	use sha2::{Digest, Sha256};
	let mut hasher = Sha256::new();
	hasher.update(input.as_bytes());
	hasher
		.finalize()
		.iter()
		.map(|b| format!("{b:02x}"))
		.collect()
}

/// Pull the `code` out of an `anthers://auth/callback?code=…` deep link.
///
/// Custom-scheme URLs parse inconsistently across platforms — `anthers://auth/callback`
/// puts `auth` in the host on some and in the path on others — so this checks the
/// scheme and reads the query, without insisting on a particular host/path split.
fn callback_code(raw: &str) -> Option<String> {
	let url = Url::parse(raw).ok()?;
	if url.scheme() != "anthers" {
		return None;
	}
	url.query_pairs()
		.find(|(k, _)| k == "code")
		.map(|(_, v)| v.into_owned())
}

fn reveal_main_window<R: Runtime>(app: &AppHandle<R>) {
	if let Some(window) = app.get_webview_window("main") {
		let _ = window.show();
		let _ = window.unminimize();
		let _ = window.set_focus();
	}
}

/// Stash the code for the boot-time pull, tell a live webview, and surface the window.
fn dispatch_code<R: Runtime>(app: &AppHandle<R>, code: String) {
	if let Some(pending) = app.try_state::<PendingCode>() {
		if let Ok(mut slot) = pending.0.lock() {
			*slot = Some(code.clone());
		}
	}
	let _ = app.emit("desktop-auth-code", code);
	reveal_main_window(app);
}

fn handle_urls<R: Runtime, S: AsRef<str>>(app: &AppHandle<R>, raws: &[S]) {
	for raw in raws {
		if let Some(code) = callback_code(raw.as_ref()) {
			dispatch_code(app, code);
			return;
		}
	}
}

// ─── Commands ────────────────────────────────────────────────────────────────

/// What the app knows at boot: the API it talks to.
#[tauri::command]
fn session_state() -> SessionState {
	SessionState {
		api_base_url: api_base_url(),
	}
}

/// Open an enrolment: mint a PKCE verifier and register its challenge with the API.
/// Returns the challenge; the verifier stays in `pending`.
async fn enroll(
	pending: &PendingEnrollment,
	label: &str,
	purpose: &str,
	token: Option<&str>,
) -> Result<String, String> {
	let verifier = random_hex();
	let challenge = sha256_hex(&verifier);

	let base = api_base_url();
	let res = post_json(
		&format!("{base}/api/auth/desktop/start"),
		&serde_json::json!({ "challenge": challenge, "label": label, "purpose": purpose }),
		token,
	)
	.await?;
	if !res.status().is_success() {
		return Err(format!("Anthers refused the request ({})", res.status()));
	}

	// Only store the enrolment once the server has accepted its challenge, so a failed
	// start can't leave a stale verifier that a later callback would try to use.
	if let Ok(mut slot) = pending.0.lock() {
		*slot = Some(Pending {
			verifier,
			challenge: challenge.clone(),
		});
	}

	Ok(challenge)
}

/// The authorize page URL for one handoff.
///
/// `purpose` is `login` for the sign-in this page was built for and `publish` for the grant
/// that reuses it. The handle rides along for the sign-in flow's own field; a publishing
/// grant takes its account from the enrollment the app bound at start, never from the URL.
fn authorize_url(
	web_base: &str,
	challenge: &str,
	handle: &str,
	purpose: &str,
) -> Result<String, String> {
	let mut url = Url::parse(&format!("{web_base}/desktop/authorize"))
		.map_err(|e| format!("Could not open your browser: {e}"))?;
	{
		let mut query = url.query_pairs_mut();
		query.append_pair("challenge", challenge);
		if !handle.is_empty() {
			query.append_pair("handle", handle);
		}
		if purpose == "publish" {
			query.append_pair("purpose", "publish");
		}
	}
	Ok(url.to_string())
}

/// Begin the browser handoff: enrol, then open the authorize page in the system
/// browser.
///
/// Returns the URL that was opened so the UI can offer it as copyable text — on a
/// machine with no default browser handler, "click here" is otherwise a dead end.
#[tauri::command]
async fn begin_sign_in(
	pending: tauri::State<'_, PendingEnrollment>,
	store: tauri::State<'_, TokenStore>,
	handle: String,
	label: String,
	purpose: Option<String>,
) -> Result<String, String> {
	let purpose = purpose.unwrap_or_else(|| "login".into());
	if purpose != "login" && purpose != "publish" {
		return Err("Unknown sign-in purpose.".into());
	}
	// A publishing grant is bound to the account this app is signed in as; the start call
	// carries the session so the server can bind it. A sign-in has no session yet.
	let token = if purpose == "publish" {
		Some(
			store
				.load()
				.ok_or("Sign in before giving the permission.")?,
		)
	} else {
		None
	};
	let challenge = enroll(&pending, &label, &purpose, token.as_deref()).await?;

	// The authorize page is served by the consumer SPA, not the API — see web_base_url().
	let url = authorize_url(&web_base_url(), &challenge, &handle, &purpose)?;
	tauri_plugin_opener::open_url(&url, None::<&str>)
		.map_err(|e| format!("Could not open your browser: {e}"))?;
	Ok(url)
}

/// Take the in-flight enrolment, if there is one. The verifier goes with it: a code is
/// single-use, and so is the enrolment behind it.
fn take_pending(pending: &PendingEnrollment) -> Result<Pending, String> {
	pending
		.0
		.lock()
		.ok()
		.and_then(|mut slot| slot.take())
		.ok_or_else(|| "This request didn't start here. Try again from the app.".to_string())
}

/// Redeem a code with the verifier of the enrolment that minted it, and persist the session.
async fn exchange_code(
	store: &TokenStore,
	code: String,
	verifier: String,
) -> Result<SignInResult, String> {
	let base = api_base_url();
	let res = post_json(
		&format!("{base}/api/auth/desktop/exchange"),
		&serde_json::json!({ "code": code, "verifier": verifier }),
		None,
	)
	.await?;
	if !res.status().is_success() {
		return Err("That approval is no longer valid. Try again.".into());
	}

	let text = res
		.text()
		.await
		.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
	sign_in_from_body(store, &text)
}

/// Take the session token out of the exchange reply and store it natively, reporting only
/// whether it will persist. The token never crosses back into JavaScript.
fn sign_in_from_body(store: &TokenStore, text: &str) -> Result<SignInResult, String> {
	let body: serde_json::Value =
		serde_json::from_str(text).map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
	let token = body
		.get("token")
		.and_then(|t| t.as_str())
		.ok_or("Anthers did not return a session.")?;

	let persistence = store.save(token);
	Ok(SignInResult { persistence })
}

/// The browser handoff's step 4: the callback code that arrived over `anthers://`.
#[tauri::command]
async fn complete_sign_in(
	pending: tauri::State<'_, PendingEnrollment>,
	store: tauri::State<'_, TokenStore>,
	code: String,
) -> Result<SignInResult, String> {
	let enrolment = take_pending(&pending)?;
	exchange_code(&store, code, enrolment.verifier).await
}

/// Wait for the enrollment to be approved, then redeem it.
///
/// 🚨 **The server is asked, rather than waited on.** The callback code can arrive over
/// `anthers://` when it lands, but a machine with no handler, a window in the background or a
/// browser that never hands off leaves the app waiting. Polling the challenge this app itself
/// registered makes the browser only the place the consent is given.
#[tauri::command]
async fn await_sign_in(
	pending: tauri::State<'_, PendingEnrollment>,
	store: tauri::State<'_, TokenStore>,
	pending_code: tauri::State<'_, PendingCode>,
) -> Result<SignInResult, String> {
	let enrolment = pending
		.0
		.lock()
		.ok()
		.and_then(|slot| slot.clone())
		.ok_or("This request didn't start here. Try again from the app.")?;
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10 * 60);
	loop {
		if std::time::Instant::now() >= deadline {
			return Err("That took too long. Start it again from the app.".into());
		}
		match get_json(&format!(
			"{}/api/auth/desktop/poll/{}",
			api_base_url(),
			enrolment.challenge
		))
		.await
		{
			// 202: the browser leg has not been approved yet. Anything else is an answer.
			Ok(res) if res.status().as_u16() == 202 => {}
			Ok(res) if res.status().is_success() => {
				let text = res
					.text()
					.await
					.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
				let body: serde_json::Value = serde_json::from_str(&text)
					.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
				if let Some(code) = body.get("code").and_then(|code| code.as_str()) {
					let result =
						exchange_code(&store, code.to_string(), enrolment.verifier.clone()).await?;
					if let Ok(mut slot) = pending.0.lock() {
						*slot = None;
					}
					// The link that opened the app carried the same code; it is spent now, and
					// leaving it for a later sign-in screen would present a dead one.
					if let Ok(mut slot) = pending_code.0.lock() {
						*slot = None;
					}
					return Ok(result);
				}
			}
			// A challenge the server no longer holds: it expired, or another path redeemed it.
			Ok(_) => return Err("That approval expired. Start it again from the app.".into()),
			// A network blip is not an answer; keep asking until the deadline.
			Err(_) => {}
		}
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
}

/// Whether an enrollment is still waiting, so a launch can resume waiting for it.
#[tauri::command]
fn has_pending_sign_in(pending: tauri::State<'_, PendingEnrollment>) -> bool {
	pending.0.lock().map(|slot| slot.is_some()).unwrap_or(false)
}

/// What a sign-in answers the webview: only how persistent the session is, never the token.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignInResult {
	persistence: Persistence,
}

/// Pull a code captured before the webview mounted. Null if there wasn't one.
#[tauri::command]
fn take_pending_code(pending: tauri::State<'_, PendingCode>) -> Option<String> {
	pending.0.lock().ok().and_then(|mut slot| slot.take())
}

/// Forget the local credential. The server-side session is ended separately by the
/// app's own sign-out call, but this must succeed regardless — a network failure
/// should never leave a usable token sitting on the machine. This is what the injected
/// runtime's `clearSession()` invokes.
#[tauri::command]
fn sign_out(store: tauri::State<'_, TokenStore>) {
	store.clear();
}

// ─── Native transport ────────────────────────────────────────────────────────

/// The cancellation handles for transport requests in flight, keyed by the caller's id.
#[derive(Default)]
struct Cancellations(Mutex<CancellationState>);

#[derive(Default)]
struct CancellationState {
	pending: HashMap<u32, tokio::sync::oneshot::Sender<()>>,
	aborted: HashSet<u32>,
}

impl Cancellations {
	/// Register a request before it starts. If its abort arrived first, the receiver is
	/// already fired.
	fn register(&self, id: u32) -> tokio::sync::oneshot::Receiver<()> {
		let (sender, receiver) = tokio::sync::oneshot::channel();
		if let Ok(mut state) = self.0.lock() {
			if state.aborted.remove(&id) {
				let _ = sender.send(());
			} else {
				state.pending.insert(id, sender);
			}
		}
		receiver
	}

	fn abort(&self, id: u32) {
		if let Ok(mut state) = self.0.lock() {
			if let Some(sender) = state.pending.remove(&id) {
				let _ = sender.send(());
			} else {
				state.aborted.insert(id);
			}
		}
	}

	fn finish(&self, id: u32) {
		if let Ok(mut state) = self.0.lock() {
			state.pending.remove(&id);
			state.aborted.remove(&id);
		}
	}
}

/// Removes a request's cancellation entry however the command ends.
struct CancellationGuard<'a> {
	cancellations: &'a Cancellations,
	id: u32,
}

impl Drop for CancellationGuard<'_> {
	fn drop(&mut self) {
		self.cancellations.finish(self.id);
	}
}

/// Perform one request through the shell's native HTTP client.
///
/// The bearer is attached here from the token store, and only when the request asks for the
/// session AND its origin is the shell's API origin; anything else asking for the session is
/// refused before it is sent. A 4xx/5xx answer resolves like any other; only network, TLS,
/// timeout, abort (and a refused or malformed request) reject.
#[tauri::command]
async fn native_transport(
	webview: tauri::Webview,
	store: tauri::State<'_, TokenStore>,
	cancellations: tauri::State<'_, Cancellations>,
	request: transport::TransportRequest,
	on_progress: Option<tauri::ipc::JavaScriptChannelId>,
) -> Result<tauri::ipc::Response, String> {
	let base = api_base_url();
	let token = match request.auth {
		transport::AuthMode::Session => store.load(),
		transport::AuthMode::None => None,
	};
	let progress: Option<tauri::ipc::Channel<transport::UploadProgress>> =
		on_progress.map(|channel| channel.channel_on(webview.clone()));
	let cancel = cancellations.register(request.id);
	let _guard = CancellationGuard {
		cancellations: cancellations.inner(),
		id: request.id,
	};
	let response = transport::execute(request, &base, token.as_deref(), Some(cancel), progress)
		.await
		.map_err(|error| error.to_string())?;
	let encoded = transport::encode_ipc_response(&response)?;
	Ok(tauri::ipc::Response::new(encoded))
}

/// Cancel a `native_transport` request in flight by the id it was given.
#[tauri::command]
fn native_transport_abort(cancellations: tauri::State<'_, Cancellations>, id: u32) {
	cancellations.abort(id);
}

// ─── Entry ───────────────────────────────────────────────────────────────────

/// Script evaluated before any app JS, defining the seam `nativeRuntime()` in
/// `@anthers/web-shared` reads. The runtime carries the API origin, the native `fetch`
/// transport and `clearSession`; it has no token accessor, and the session stays in Rust.
fn initialization_script(api_base: &str) -> String {
	let base_literal = serde_json::to_string(api_base).unwrap_or_else(|_| "\"\"".into());
	include_str!("runtime.js").replacen("__ANTHERS_API_BASE_URL__", &base_literal, 1)
}

fn main() {
	let store = TokenStore::default();
	// Warm the store at boot so the first transport request does not block on the keychain.
	let _ = store.load();
	let api_base = api_base_url();

	tauri::Builder::default()
		// Must be first: an OS deep-link activation can spawn a fresh process, and the
		// callback code must reach the instance that holds the PKCE verifier — a second
		// instance has no verifier and could only fail the exchange.
		.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
			reveal_main_window(app);
			handle_urls(app, &argv);
		}))
		.plugin(tauri_plugin_http::init())
		// 🚨 The opener plugin is NOT registered, and that is the defense rather than an
		// omission. The sign-in handoff opens the authorize page from Rust with
		// `tauri_plugin_opener::open_url`, a plain function that needs no plugin, so the
		// webview keeps no command that opens an address and no script in the window can
		// turn the shell into a launcher. `capabilities/default.json` carried
		// `opener:default` until the CSP task removed the last need for it — registering
		// the plugin again would hand that surface back.
		.plugin(tauri_plugin_deep_link::init())
		// The whole-app updater: release builds check the channel and apply at restart.
		.plugin(tauri_plugin_updater::Builder::new().build())
		.manage(store)
		.manage(PendingEnrollment::default())
		.manage(PendingCode::default())
		.manage(Cancellations::default())
		.setup(move |app| {
			if let Some(window) = app.get_webview_window("main") {
				let _ = window.eval(initialization_script(&api_base));
			}

			// In dev there is no installed bundle to own the scheme, so bind it to the
			// running dev binary so `xdg-open 'anthers://auth/callback?code=…'` works.
			// Release relies on the installer's association instead.
			#[cfg(debug_assertions)]
			{
				let _ = app.deep_link().register("anthers");
			}

			// Cold start (Linux/Windows carry the launch URL in argv) and live opens
			// (macOS, and re-deliveries) funnel through the same dispatch.
			if let Ok(Some(urls)) = app.deep_link().get_current() {
				let raws: Vec<String> = urls.iter().map(|u| u.as_str().to_string()).collect();
				handle_urls(app.handle(), &raws);
			}
			let handle = app.handle().clone();
			app.deep_link().on_open_url(move |event| {
				let raws: Vec<String> = event
					.urls()
					.iter()
					.map(|u| u.as_str().to_string())
					.collect();
				handle_urls(&handle, &raws);
			});

			// Spawned so the check and download never block startup; a failure here is
			// a log line, never a crash. The function itself no-ops on dev builds.
			{
				let handle = app.handle().clone();
				tauri::async_runtime::spawn(async move {
					if let Err(err) = updates::auto_update(&handle).await {
						eprintln!("Updater check failed (not fatal): {err}");
					}
				});
			}
			Ok(())
		})
		.invoke_handler(tauri::generate_handler![
			session_state,
			begin_sign_in,
			await_sign_in,
			has_pending_sign_in,
			complete_sign_in,
			take_pending_code,
			sign_out,
			native_transport,
			native_transport_abort
		])
		.run(tauri::generate_context!())
		.expect("error while running Anthers");
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_sign_in_stores_the_token_natively_and_returns_no_token_to_javascript() {
		let store = TokenStore::default();
		let result = sign_in_from_body(&store, r#"{"token":"FAKE-EXAMPLE-session-token"}"#)
			.expect("valid exchange reply");
		let serialized = serde_json::to_value(&result).expect("serializable result");
		assert!(
			serialized.get("token").is_none(),
			"the sign-in result must not carry the token"
		);
		assert!(serialized["persistence"].is_string());
		assert_eq!(store.load().as_deref(), Some("FAKE-EXAMPLE-session-token"));
		store.clear();
		assert_eq!(store.load(), None);
		assert!(sign_in_from_body(&store, r#"{"persistence":"keychain"}"#).is_err());
	}

	#[test]
	fn the_session_state_does_not_hand_a_token_to_javascript() {
		let state = SessionState {
			api_base_url: "https://anthers.org".into(),
		};
		let serialized = serde_json::to_value(&state).unwrap();
		assert!(serialized.get("token").is_none());
		assert_eq!(serialized["apiBaseUrl"], "https://anthers.org");
	}

	#[test]
	fn the_injected_runtime_has_a_native_transport_and_no_token_accessor() {
		let script = initialization_script("https://anthers.org");
		assert!(script.contains("__ANTHERS_NATIVE__"));
		assert!(script.contains("https://anthers.org"));
		assert!(script.contains("clearSession"));
		assert!(!script.contains("getToken"));
		assert!(!script.contains("setToken"));
		assert!(!script.contains("__ANTHERS_API_BASE_URL__"));
	}

	#[test]
	fn callback_code_reads_the_query_from_a_standard_callback_url() {
		assert_eq!(
			callback_code("anthers://auth/callback?code=abc123"),
			Some("abc123".into())
		);
	}

	#[test]
	fn callback_code_does_not_insist_on_the_platforms_host_path_split() {
		// Custom-scheme URL parsing differs per platform — some put `auth` in the host,
		// which here changes only what precedes the query; every anthers:// spelling
		// that carries the query must yield the code.
		assert_eq!(
			callback_code("anthers://callback?code=abc123"),
			Some("abc123".into())
		);
		assert_eq!(
			callback_code("anthers:auth/callback?code=abc123"),
			Some("abc123".into())
		);
	}

	#[test]
	fn callback_code_rejects_other_schemes_and_codeless_callbacks() {
		assert_eq!(
			callback_code("https://anthers.org/desktop/authorize?code=abc123"),
			None
		);
		assert_eq!(callback_code("anthers://auth/callback"), None);
		assert_eq!(callback_code("not a url"), None);
	}

	#[test]
	fn a_publish_grant_carries_its_purpose_and_the_apps_handle() {
		let url = authorize_url(
			"https://anthers.org",
			"abc123",
			"alice.anthers.social",
			"publish",
		)
		.unwrap();
		let parsed = Url::parse(&url).unwrap();
		let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
		assert_eq!(params.get("challenge").map(String::as_str), Some("abc123"));
		assert_eq!(
			params.get("handle").map(String::as_str),
			Some("alice.anthers.social")
		);
		assert_eq!(params.get("purpose").map(String::as_str), Some("publish"));
	}

	#[test]
	fn a_sign_in_does_not_claim_a_purpose_or_a_handle_it_does_not_have() {
		let url = authorize_url("https://anthers.org", "abc123", "", "login").unwrap();
		let parsed = Url::parse(&url).unwrap();
		let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
		assert_eq!(params.get("challenge").map(String::as_str), Some("abc123"));
		assert!(!params.contains_key("purpose"));
		assert!(!params.contains_key("handle"));
	}

	#[test]
	fn the_conf_paths_resolve_from_the_bases_the_readme_warns_about() {
		// The README's config-path warning: `frontendDist` and `licenseFile` resolve
		// from src-tauri/, while the before-commands run from the app dir — a wrong
		// number of `../` breaks only at a real `tauri build` and never at `cargo
		// check`. This asserts each target exists at the base its setting resolves
		// from, so a path edit that looks right again cannot sit broken.
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		let src_tauri = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
		let dist = conf["build"]["frontendDist"].as_str().unwrap();
		let license = conf["bundle"]["licenseFile"].as_str().unwrap();
		assert!(src_tauri.join(dist).join("index.html").is_file());
		assert!(src_tauri.join(license).is_file());
		// The before-commands run from the app dir and name only repo-local scripts.
		for cmd in [
			conf["build"]["beforeDevCommand"].as_str().unwrap(),
			conf["build"]["beforeBuildCommand"].as_str().unwrap(),
		] {
			assert!(
				cmd.starts_with("bun "),
				"before-command must run under bun, got {cmd}"
			);
		}
	}

	#[test]
	fn the_shell_carries_no_native_sidecars() {
		// The shell's contract is the one-to-one web experience: it bundles the web
		// app and adds only the session handoff, the deep link, the keychain token
		// and the updater. tauri-build validates `bundle.externalBin` at compile
		// time, so a sidecar sneaking back into the config fails here before CI —
		// and if native capability returns for a desktop feature, removing this
		// assertion belongs in that decision's diff, beside the capability itself.
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		assert!(
			conf["bundle"]["externalBin"].is_null(),
			"the wrap-only shell bundles no external binaries"
		);
		for cmd in [
			conf["build"]["beforeDevCommand"].as_str().unwrap(),
			conf["build"]["beforeBuildCommand"].as_str().unwrap(),
		] {
			assert!(
				!cmd.contains("sidecar") && !cmd.contains("fetch-ffmpeg"),
				"before-commands resolve only the web app, got {cmd}"
			);
		}
	}

	#[test]
	fn the_window_runs_under_a_policy_and_opens_nothing() {
		// Two properties that belong beside the other config assertions: a packaged
		// build carries a content security policy, and the window has no command that
		// opens an address. The policy's sources are read rather than restated, so a
		// later edit that relaxes one stays visible in its own diff; what fails here is
		// a policy that quietly goes back to `null`, or a permission that hands the
		// opener surface to a script in the window.
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		let csp = &conf["app"]["security"]["csp"];
		assert!(csp.is_object(), "a packaged build runs under a CSP");
		assert_eq!(csp["default-src"], "'self'");
		assert_eq!(csp["object-src"], "'none'");
		assert_eq!(csp["base-uri"], "'none'");
		assert!(
			!csp.to_string().contains("unsafe-eval"),
			"the release policy never allows eval"
		);

		let caps_text = std::fs::read_to_string(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/capabilities/default.json"
		))
		.unwrap();
		let caps: serde_json::Value = serde_json::from_str(&caps_text).unwrap();
		let permissions: Vec<&str> = caps["permissions"]
			.as_array()
			.expect("the default capability lists its permissions")
			.iter()
			.filter_map(|p| p.as_str())
			.collect();
		assert!(
			!permissions.iter().any(|p| p.starts_with("opener")),
			"the window opens nothing itself: {permissions:?}"
		);
	}

	/// Media elements must be allowed to follow delivery's redirect.
	///
	/// Every audio and video route answers with a 302 to a short-lived signed object on the
	/// storage endpoint, and a media element follows that redirect itself. CSP checks the
	/// redirected address against `media-src`, so a policy naming only the API origin blocks
	/// the bytes after the API has already admitted the request. The storage origin is read
	/// out of `connect-src` rather than restated: the two entries are the same deployment
	/// constant, and a move that updates one without the other is exactly this regression.
	#[test]
	fn media_elements_may_follow_delivery_to_the_storage_endpoint() {
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		let csp = &conf["app"]["security"]["csp"];

		let media = csp["media-src"]
			.as_str()
			.expect("media-src is a source list");
		let connect = csp["connect-src"]
			.as_str()
			.expect("connect-src is a source list");
		let storage = connect
			.split_whitespace()
			.find(|source| source.ends_with(".r2.cloudflarestorage.com"))
			.unwrap_or_else(|| panic!("connect-src names the signed-media host: {connect}"));
		assert!(
			media.split_whitespace().any(|source| source == storage),
			"media-src admits the host a delivery redirect lands on ({storage}): {media}"
		);
		assert!(
			media.split_whitespace().any(|source| source == "blob:"),
			"media-src admits the blob a MediaSource player attaches: {media}"
		);
	}
}
