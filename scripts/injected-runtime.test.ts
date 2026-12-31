// SPDX-License-Identifier: Apache-2.0
//
// The shell's injected runtime script, exercised against a fake Tauri IPC seam.
//
// The script is what the webview actually receives before any app JavaScript, so its
// mapping — request shape, base64 bodies, the progress channel, abort, response decoding
// and the absence of any token accessor — is pinned here rather than only in Rust.
import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const template = readFileSync(
	join(import.meta.dir, "..", "src-tauri", "src", "runtime.js"),
	"utf8",
);
const API_BASE = "https://api.example";

type InvokeCall = { cmd: string; args: Record<string, unknown> | undefined };
type Callback = (data: unknown) => void;

function envelope(
	status: number,
	statusText: string,
	headers: Record<string, string>,
	body: Uint8Array | string,
): ArrayBuffer {
	const bytes = typeof body === "string" ? new TextEncoder().encode(body) : body;
	const meta = new TextEncoder().encode(JSON.stringify({ status, statusText, headers }));
	const out = new Uint8Array(4 + meta.length + bytes.length);
	new DataView(out.buffer).setUint32(0, meta.length);
	out.set(meta, 4);
	out.set(bytes, 4 + meta.length);
	return out.buffer;
}

function installRuntime(invokeHandler: (cmd: string, args?: Record<string, unknown>) => unknown) {
	const calls: InvokeCall[] = [];
	const callbacks = new Map<number, Callback>();
	let nextCallbackId = 100;
	const internals = {
		invoke: (cmd: string, args?: Record<string, unknown>) => {
			calls.push({ cmd, args });
			return Promise.resolve(invokeHandler(cmd, args));
		},
		transformCallback: (callback: Callback) => {
			const id = nextCallbackId++;
			callbacks.set(id, callback);
			return id;
		},
		unregisterCallback: (id: number) => {
			callbacks.delete(id);
		},
	};
	const g = globalThis as {
		window?: unknown;
		__TAURI_INTERNALS__?: unknown;
		__ANTHERS_NATIVE__?: any;
		__ANTHERS_DESKTOP__?: any;
	};
	const hadWindow = Object.prototype.hasOwnProperty.call(g, "window");
	const previousWindow = g.window;
	g.window = g;
	g.__TAURI_INTERNALS__ = internals;
	delete g.__ANTHERS_NATIVE__;
	delete g.__ANTHERS_DESKTOP__;
	const script = template.replace("__ANTHERS_API_BASE_URL__", JSON.stringify(API_BASE));
	new Function(script)();
	const runtime = g.__ANTHERS_NATIVE__;
	return {
		runtime,
		calls,
		callbacks,
		restore: () => {
			delete g.__ANTHERS_NATIVE__;
			delete g.__ANTHERS_DESKTOP__;
			delete g.__TAURI_INTERNALS__;
			if (hadWindow) g.window = previousWindow;
			else delete g.window;
		},
	};
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("the shell's injected runtime", () => {
	it("publishes a transport runtime with no token accessor", () => {
		const { runtime, restore } = installRuntime(() => envelope(200, "OK", {}, ""));
		try {
			expect(runtime.platform).toBe("desktop");
			expect(runtime.apiBaseUrl).toBe(API_BASE);
			expect(typeof runtime.fetch).toBe("function");
			expect(typeof runtime.clearSession).toBe("function");
			expect("getToken" in runtime).toBe(false);
			expect("setToken" in runtime).toBe(false);
			expect((globalThis as { __ANTHERS_DESKTOP__?: unknown }).__ANTHERS_DESKTOP__).toBe(runtime);
		} finally {
			restore();
		}
	});

	it("sends a request natively and decodes the binary response envelope", async () => {
		const responseBody = new TextEncoder().encode('{"user":null}');
		const { runtime, calls, restore } = installRuntime((cmd) =>
			cmd === "native_transport"
				? envelope(200, "OK", { "content-type": "application/json" }, responseBody)
				: undefined,
		);
		try {
			const answer = await runtime.fetch({
				method: "post",
				url: `${API_BASE}/api/auth/me`,
				headers: { "Content-Type": "application/json", Authorization: "Bearer should-not-pass" },
				auth: "session",
				body: { kind: "text", text: '{"a":1}' },
			});
			expect(calls).toHaveLength(1);
			expect(calls[0].cmd).toBe("native_transport");
			expect(calls[0].args?.request).toEqual({
				id: expect.any(Number),
				method: "POST",
				url: `${API_BASE}/api/auth/me`,
				headers: { "Content-Type": "application/json" },
				auth: "session",
				body: { kind: "text", text: '{"a":1}' },
			});
			expect(calls[0].args?.onProgress).toBeNull();
			expect(answer.status).toBe(200);
			expect(answer.statusText).toBe("OK");
			expect(answer.headers).toEqual({ "content-type": "application/json" });
			expect(Array.from(answer.body)).toEqual(Array.from(responseBody));
		} finally {
			restore();
		}
	});

	it("encodes byte and form bodies for the native command", async () => {
		const { runtime, calls, restore } = installRuntime((cmd) =>
			cmd === "native_transport" ? envelope(200, "OK", {}, "") : undefined,
		);
		try {
			await runtime.fetch({
				method: "PUT",
				url: "https://storage.example/part",
				headers: {},
				auth: "none",
				body: { kind: "bytes", bytes: new Uint8Array([1, 2, 3, 4]).buffer },
			});
			expect(calls[0].args?.request.auth).toBe("none");
			expect(calls[0].args?.request.body).toEqual({ kind: "bytes", data: "AQIDBA==" });

			await runtime.fetch({
				method: "POST",
				url: `${API_BASE}/api/upload`,
				headers: {},
				auth: "session",
				body: {
					kind: "form",
					entries: [
						{ kind: "field", name: "mediaType", value: "video" },
						{
							kind: "file",
							name: "file",
							filename: "note.txt",
							contentType: "text/plain",
							blob: new Blob([new Uint8Array([104, 105])]),
						},
					],
				},
			});
			expect(calls[1].args?.request.body).toEqual({
				kind: "form",
				entries: [
					{ kind: "field", name: "mediaType", value: "video" },
					{
						kind: "file",
						name: "file",
						filename: "note.txt",
						contentType: "text/plain",
						data: "aGk=",
					},
				],
			});
		} finally {
			restore();
		}
	});

	it("reports upload progress through the channel to onUploadProgress", async () => {
		let resolveInvoke: (value: unknown) => void = () => {};
		const pending = new Promise((resolve) => {
			resolveInvoke = resolve;
		});
		const { runtime, calls, callbacks, restore } = installRuntime((cmd) =>
			cmd === "native_transport" ? pending : undefined,
		);
		try {
			const progress: Array<[number, number | null]> = [];
			const answered = runtime.fetch({
				method: "PUT",
				url: "https://storage.example/part",
				headers: {},
				auth: "none",
				body: { kind: "bytes", bytes: new Uint8Array([1, 2, 3]) },
				onUploadProgress: (loaded: number, total: number | null) => progress.push([loaded, total]),
			});
			while (calls.length === 0) await tick();
			const channel = calls[0].args?.onProgress as { toJSON(): string };
			const channelId = Number(channel.toJSON().replace("__CHANNEL__:", ""));
			const deliver = callbacks.get(channelId);
			expect(deliver).toBeDefined();
			deliver?.({ index: 0, message: { loaded: 2, total: 3 } });
			deliver?.({ index: 1, message: { loaded: 3, total: 3 } });
			deliver?.({ end: true, index: 2 });
			resolveInvoke(envelope(200, "OK", {}, ""));
			const answer = await answered;
			expect(answer.status).toBe(200);
			expect(progress).toEqual([
				[2, 3],
				[3, 3],
			]);
			expect(callbacks.has(channelId)).toBe(false);
		} finally {
			restore();
		}
	});

	it("rejects with an AbortError and cancels the native request when the signal fires", async () => {
		let resolveInvoke: (value: unknown) => void = () => {};
		const pending = new Promise((resolve) => {
			resolveInvoke = resolve;
		});
		const { runtime, calls, restore } = installRuntime((cmd) =>
			cmd === "native_transport" ? pending : undefined,
		);
		try {
			const controller = new AbortController();
			const answered = runtime.fetch({
				method: "GET",
				url: `${API_BASE}/api/slow`,
				headers: {},
				auth: "session",
				signal: controller.signal,
			});
			const outcome = answered.then(
				() => null,
				(error: unknown) => error as Error,
			);
			while (calls.length === 0) await tick();
			const requestId = (calls[0].args?.request as { id: number }).id;
			controller.abort();
			const error = await outcome;
			expect(error?.name).toBe("AbortError");
			await tick();
			const abortCall = calls.find((call) => call.cmd === "native_transport_abort");
			expect(abortCall?.args).toEqual({ id: requestId });
			resolveInvoke(envelope(200, "OK", {}, ""));
		} finally {
			restore();
		}
	});

	it("clears the session through the sign_out command", async () => {
		const { runtime, calls, restore } = installRuntime(() => undefined);
		try {
			await runtime.clearSession();
			expect(calls.map((call) => call.cmd)).toEqual(["sign_out"]);
		} finally {
			restore();
		}
	});
});
