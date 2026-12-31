// SPDX-License-Identifier: Apache-2.0
//
// The runtime script injected into the webview before any app JavaScript runs.
//
// The session token is held by the shell in Rust and never appears in this file or in any
// value it publishes. `fetch` is the native transport: it forwards every API request and
// upload to the `native_transport` command, which attaches the bearer itself for the
// shell's own API origin and refuses to attach it anywhere else. The shell supplies the
// JSON-encoded API origin at injection time in place of the placeholder below.
(() => {
	const apiBaseUrl = __ANTHERS_API_BASE_URL__;
	const internals = window.__TAURI_INTERNALS__;
	let nextRequestId = 1;

	const abortError = () => {
		if (typeof DOMException === "function") return new DOMException("Aborted", "AbortError");
		const error = new Error("Aborted");
		error.name = "AbortError";
		return error;
	};

	const base64 = (bytes) => {
		const chunk = 0x8000;
		let binary = "";
		for (let at = 0; at < bytes.length; at += chunk) {
			binary += String.fromCharCode.apply(null, bytes.subarray(at, at + chunk));
		}
		return btoa(binary);
	};

	const hasHeader = (headers, name) =>
		Object.keys(headers).some((key) => key.toLowerCase() === name);

	const prepareHeaders = (request) => {
		const out = {};
		for (const [name, value] of Object.entries(request.headers ?? {})) {
			if (name.toLowerCase() === "authorization") continue;
			out[name] = String(value);
		}
		return out;
	};

	const prepareBody = async (request, headers) => {
		const body = request.body;
		if (body == null) return null;
		switch (body.kind) {
			case "text":
				return {
					kind: "text",
					text: typeof body.text === "string" ? body.text : String(body.text ?? ""),
				};
			case "bytes": {
				const source = body.bytes;
				const bytes =
					source instanceof Uint8Array
						? source
						: source instanceof ArrayBuffer
							? new Uint8Array(source)
							: ArrayBuffer.isView(source)
								? new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
								: null;
				if (!bytes) {
					throw new Error("This request body cannot be sent through the shell transport.");
				}
				return { kind: "bytes", data: base64(bytes) };
			}
			case "blob": {
				if (body.contentType && !hasHeader(headers, "content-type")) {
					headers["Content-Type"] = body.contentType;
				}
				const buffer = await body.blob.arrayBuffer();
				return { kind: "bytes", data: base64(new Uint8Array(buffer)) };
			}
			case "form": {
				const entries = [];
				for (const entry of body.entries ?? []) {
					if (!entry) continue;
					if (entry.kind === "field") {
						entries.push({
							kind: "field",
							name: String(entry.name),
							value:
								typeof entry.value === "string"
									? entry.value
									: String(entry.value ?? ""),
						});
					} else if (entry.kind === "file") {
						const buffer = await entry.blob.arrayBuffer();
						entries.push({
							kind: "file",
							name: String(entry.name),
							filename: String(entry.filename ?? "blob"),
							contentType: String(entry.contentType ?? "application/octet-stream"),
							data: base64(new Uint8Array(buffer)),
						});
					}
				}
				return { kind: "form", entries };
			}
			default:
				throw new Error("This request body cannot be sent through the shell transport.");
		}
	};

	const createChannel = (onMessage) => {
		let id;
		let nextIndex = 0;
		let endIndex;
		let closed = false;
		const pending = new Map();
		const cleanup = () => {
			if (closed) return;
			closed = true;
			internals.unregisterCallback(id);
		};
		id = internals.transformCallback((raw) => {
			if (!raw || typeof raw !== "object") return;
			const index = raw.index;
			if ("end" in raw) {
				if (index === nextIndex) cleanup();
				else endIndex = index;
				return;
			}
			const deliver = (message) => {
				try {
					onMessage(message);
				} catch {}
			};
			if (index === nextIndex) {
				deliver(raw.message);
				nextIndex += 1;
				while (pending.has(nextIndex)) {
					const message = pending.get(nextIndex);
					pending.delete(nextIndex);
					deliver(message);
					nextIndex += 1;
				}
				if (nextIndex === endIndex) cleanup();
			} else {
				pending.set(index, raw.message);
			}
		});
		return { toJSON: () => `__CHANNEL__:${id}` };
	};

	const decodeResponse = (raw) => {
		let bytes;
		if (raw instanceof ArrayBuffer) bytes = new Uint8Array(raw);
		else if (raw instanceof Uint8Array) bytes = raw;
		else if (Array.isArray(raw)) bytes = Uint8Array.from(raw);
		else if (raw && typeof raw === "object" && typeof raw.length === "number") {
			bytes = Uint8Array.from(raw);
		} else {
			throw new Error("The shell transport returned an unexpected response.");
		}
		if (bytes.byteLength < 4) {
			throw new Error("The shell transport returned an empty response.");
		}
		const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
		const metaLength = view.getUint32(0);
		const metaEnd = 4 + metaLength;
		if (metaEnd > bytes.byteLength) {
			throw new Error("The shell transport returned a truncated response.");
		}
		const meta = JSON.parse(new TextDecoder().decode(bytes.subarray(4, metaEnd)));
		return {
			status: meta.status,
			statusText: meta.statusText || "",
			headers: meta.headers || {},
			body: bytes.slice(metaEnd),
		};
	};

	const fetch = async (request) => {
		if (!request || typeof request !== "object") {
			throw new Error("The shell transport expects a request object.");
		}
		const signal = request.signal;
		if (signal?.aborted) throw abortError();
		const id = nextRequestId++;
		const headers = prepareHeaders(request);
		const body = await prepareBody(request, headers);
		if (signal?.aborted) throw abortError();

		let progressChannel = null;
		if (typeof request.onUploadProgress === "function") {
			const onUploadProgress = request.onUploadProgress;
			progressChannel = createChannel((message) => {
				if (!message || typeof message !== "object") return;
				const loaded = Number(message.loaded) || 0;
				const total = message.total == null ? null : Number(message.total);
				try {
					onUploadProgress(loaded, total);
				} catch {}
			});
		}

		let aborted = false;
		let onAbort;
		const abortedPromise = signal
			? new Promise((_, reject) => {
					onAbort = () => {
						aborted = true;
						internals.invoke("native_transport_abort", { id }).catch(() => {});
						reject(abortError());
					};
					signal.addEventListener("abort", onAbort, { once: true });
				})
			: null;

		try {
			const invocation = internals.invoke("native_transport", {
				request: {
					id,
					method: String(request.method || "GET").toUpperCase(),
					url: String(request.url),
					headers,
					auth: request.auth === "session" ? "session" : "none",
					body,
				},
				onProgress: progressChannel,
			});
			const raw = await (abortedPromise ? Promise.race([invocation, abortedPromise]) : invocation);
			if (aborted) throw abortError();
			return decodeResponse(raw);
		} catch (error) {
			if (aborted || error === "Aborted") throw abortError();
			if (error instanceof Error) throw error;
			throw new Error(typeof error === "string" ? error : "Could not complete the request.");
		} finally {
			if (signal && onAbort) signal.removeEventListener("abort", onAbort);
		}
	};

	const clearSession = () => internals.invoke("sign_out");

	const runtime = {
		platform: "desktop",
		apiBaseUrl,
		fetch,
		clearSession,
	};
	globalThis.__ANTHERS_NATIVE__ = runtime;
	globalThis.__ANTHERS_DESKTOP__ = runtime;
})();
