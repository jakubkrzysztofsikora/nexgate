/**
 * Bielik regulated Pi harness.
 *
 * Every tool call is gated by a signed policy manifest and recorded in the
 * Control API's hash-chained ledger before any result is returned. If the
 * manifest is missing, expired or unverifiable, the gate blocks all tools.
 */
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as net from "node:net";
import * as path from "node:path";
import * as https from "node:https";
import {
  isRecord,
  publicKeyFingerprint,
  sha256Hex,
  stableStringify,
  verifyManifestEnvelope,
  type Manifest,
} from "./canonical";

type HarnessConfig = {
  control_url: string;
  ca: string;
  cert: string;
  key: string;
  signing_key: string;
  control_public_key: string;
  model: { url: string; id: string };
};

type HarnessState = {
  config: HarnessConfig;
  controlKeyPem: string;
  sessionId: string;
  genesis: string;
  prev: string;
  seq: number;
  manifest: Manifest;
  signingKey: crypto.KeyObject;
  lastOk: number;
};

let state: HarnessState | null = null;
let appendQueue: Promise<void> = Promise.resolve();

const HEARTBEAT_MAX_AGE_MS = 5 * 60 * 1000;
const MAX_RESPONSE_CHARS = 24_000;

function loadConfig(): HarnessConfig {
  const configPath = process.env.HARNESS_CONFIG;
  if (!configPath) {
    throw new Error("HARNESS_CONFIG is required (path to client.json)");
  }
  const raw: unknown = JSON.parse(fs.readFileSync(configPath, "utf8"));
  if (!isRecord(raw)) throw new Error("client config must be a JSON object");
  const strings = ["control_url", "ca", "cert", "key", "signing_key", "control_public_key"] as const;
  for (const key of strings) {
    if (typeof raw[key] !== "string") throw new Error(`client config ${key} is required`);
  }
  const model = isRecord(raw.model) ? raw.model : {};
  const base = path.dirname(path.resolve(configPath));
  const resolve = (value: string) => path.resolve(base, value);
  return {
    control_url: raw.control_url as string,
    ca: resolve(raw.ca as string),
    cert: resolve(raw.cert as string),
    key: resolve(raw.key as string),
    signing_key: resolve(raw.signing_key as string),
    control_public_key: resolve(raw.control_public_key as string),
    model: {
      url: typeof model.url === "string" ? model.url : "",
      id: typeof model.id === "string" ? model.id : "",
    },
  };
}

function controlRequest(
  config: HarnessConfig,
  method: string,
  route: string,
  body?: unknown,
  timeoutMs = 20_000,
): Promise<unknown> {
  const { promise, resolve, reject } = Promise.withResolvers<unknown>();
  const target = new URL(config.control_url);
  const payload = body === undefined ? undefined : Buffer.from(JSON.stringify(body), "utf8");
  const isIp = net.isIP(target.hostname) !== 0;
  const request = https.request(
    {
      hostname: target.hostname,
      port: target.port ? Number(target.port) : 443,
      path: route,
      method,
      ca: fs.readFileSync(config.ca),
      cert: fs.readFileSync(config.cert),
      key: fs.readFileSync(config.key),
      rejectUnauthorized: true,
      servername: isIp ? undefined : target.hostname,
      minVersion: "TLSv1.3",
      timeout: timeoutMs,
      headers: payload
        ? { "Content-Type": "application/json", "Content-Length": payload.length }
        : {},
    },
    (response) => {
      const chunks: Buffer[] = [];
      response.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
      response.on("end", () => {
        const text = Buffer.concat(chunks).toString("utf8");
        let data: unknown;
        try {
          data = text ? JSON.parse(text) : {};
        } catch {
          reject(new Error(`control API returned non-JSON (${response.statusCode})`));
          return;
        }
        if ((response.statusCode ?? 500) >= 300) {
          const message = isRecord(data) && isRecord(data.error) && typeof data.error.message === "string"
            ? data.error.message
            : `control API returned ${response.statusCode}`;
          reject(new Error(message));
          return;
        }
        resolve(data);
      });
    },
  );
  request.on("timeout", () => request.destroy(new Error("control API timeout")));
  request.on("error", (error) => reject(error));
  request.end(payload);
  return promise;
}

function requireState(): HarnessState {
  if (!state) throw new Error("harness session is not established");
  if (Date.now() - state.lastOk > HEARTBEAT_MAX_AGE_MS) {
    throw new Error("control API heartbeat is stale; refusing tool execution");
  }
  const expires = Date.parse(state.manifest.expires_at);
  if (!Number.isFinite(expires) || expires <= Date.now()) {
    throw new Error("policy manifest has expired");
  }
  return state;
}

function requireTool(name: string): HarnessState {
  const current = requireState();
  const rule = current.manifest.tools[name];
  if (!rule || rule.enabled !== true) {
    throw new Error(`tool ${name} is not enabled by the signed policy`);
  }
  return current;
}

function parseReceipt(value: unknown): Receipt {
  if (!isRecord(value) || typeof value.event_hash !== "string") {
    throw new Error("receipt is malformed");
  }
  return {
    schema: value.schema,
    session_id: value.session_id,
    seq: value.seq,
    event_hash: value.event_hash,
    received_at: value.received_at,
    key_fingerprint: value.key_fingerprint,
    server_sig: value.server_sig,
  };
}

function verifyReceipt(current: HarnessState, rawReceipt: unknown): Receipt {
  const receipt = parseReceipt(rawReceipt);
  if (receipt.key_fingerprint !== publicKeyFingerprint(current.controlKeyPem)) {
    throw new Error("receipt was not signed by the pinned control key");
  }
  const body = {
    schema: receipt.schema,
    session_id: receipt.session_id,
    seq: receipt.seq,
    event_hash: receipt.event_hash,
    received_at: receipt.received_at,
  };
  const signature = Buffer.from(String(receipt.server_sig ?? ""), "base64");
  if (!crypto.verify(null, Buffer.from(stableStringify(body), "utf8"), current.controlKeyPem, signature)) {
    throw new Error("receipt signature is invalid");
  }
  return receipt;
}

async function appendEventNow(
  current: HarnessState,
  eventType: string,
  payload: Record<string, unknown>,
  actor: "agent" | "operator",
): Promise<Receipt> {
  const body = {
    session_id: current.sessionId,
    seq: current.seq + 1,
    timestamp_utc: new Date().toISOString(),
    prev_hash: current.prev,
    event_type: eventType,
    actor,
    payload,
    payload_hash: sha256Hex(stableStringify(payload)),
  };
  const signature = crypto
    .sign(null, Buffer.from(stableStringify(body), "utf8"), current.signingKey)
    .toString("base64");
  const response = await controlRequest(current.config, "POST", "/v1/events", {
    session_id: current.sessionId,
    event: { ...body, client_sig: signature },
  });
  if (!isRecord(response)) throw new Error("control API returned no receipt");
  const receipt = verifyReceipt(current, response.receipt);
  current.seq += 1;
  current.prev = receipt.event_hash;
  current.lastOk = Date.now();
  return receipt;
}

// Pi executes sibling tool calls concurrently. Ledger positions are built from the head,
// so signing and advancement must be serialized per session or two calls race for one seq.
function appendEvent(
  current: HarnessState,
  eventType: string,
  payload: Record<string, unknown>,
  actor: "agent" | "operator" = "agent",
): Promise<Receipt> {
  const next = appendQueue.then(() => appendEventNow(current, eventType, payload, actor));
  appendQueue = next.then(
    () => undefined,
    () => undefined,
  );
  return next;
}

async function beginSession(config: HarnessConfig): Promise<HarnessState> {
  const signingKey = crypto.createPrivateKey(fs.readFileSync(config.signing_key, "utf8"));
  const signingPublicPem = crypto
    .createPublicKey(signingKey)
    .export({ type: "spki", format: "pem" })
    .toString();
  const controlKeyPem = fs.readFileSync(config.control_public_key, "utf8");
  const response = await controlRequest(config, "POST", "/v1/session", {
    client_nonce: crypto.randomBytes(16).toString("hex"),
    signing_public_key: signingPublicPem,
    model: config.model,
  });
  if (!isRecord(response)) throw new Error("control API returned no session");
  const sessionId = response.session_id;
  const genesis = response.genesis_hash;
  if (typeof sessionId !== "string" || typeof genesis !== "string") {
    throw new Error("control API session response is malformed");
  }
  const manifest = verifyManifestEnvelope(response.manifest, controlKeyPem);
  if (manifest.session_id !== sessionId || manifest.genesis_hash !== genesis) {
    throw new Error("manifest does not match the issued session");
  }
  return {
    config,
    controlKeyPem,
    sessionId,
    genesis,
    prev: genesis,
    seq: 0,
    manifest,
    signingKey,
    lastOk: Date.now(),
  };
}

function textResult(text: string, details: Record<string, unknown> = {}) {
  return { content: [{ type: "text" as const, text }], details };
}

function truncate(text: string): string {
  if (text.length <= MAX_RESPONSE_CHARS) return text;
  return `${text.slice(0, MAX_RESPONSE_CHARS)}\n… truncated (${text.length} chars)`;
}

function readString(record: Record<string, unknown>, key: string): string | undefined {
  const value = record[key];
  return typeof value === "string" ? value : undefined;
}

function readNumber(record: Record<string, unknown>, key: string): number | undefined {
  const value = record[key];
  return typeof value === "number" ? value : undefined;
}

async function modelChat(config: HarnessConfig, system: string, user: string): Promise<string> {
  const endpoint = `${config.model.url.replace(/\/$/, "")}/chat/completions`;
  const payload = {
    model: config.model.id,
    messages: [
      { role: "system", content: system },
      { role: "user", content: user },
    ],
    temperature: 0,
    max_tokens: 320,
  };
  const response = await fetch(endpoint, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
    signal: AbortSignal.timeout(120_000),
  });
  const raw = await response.text();
  if (!response.ok) {
    throw new Error(`model endpoint returned ${response.status}: ${raw.slice(0, 400)}`);
  }
  const data: unknown = JSON.parse(raw);
  if (!isRecord(data) || !Array.isArray(data.choices) || !isRecord(data.choices[0])) {
    throw new Error("model endpoint returned an unexpected payload");
  }
  const message = data.choices[0].message;
  if (!isRecord(message) || typeof message.content !== "string" || !message.content) {
    throw new Error("model endpoint returned no message content");
  }
  return message.content;
}

export default function harnessExtension(pi: ExtensionAPI) {
  const config = loadConfig();

  pi.on("session_start", async (_event, ctx) => {
    try {
      state = await beginSession(config);
      ctx.ui.notify(
        `harness: session ${state.sessionId} established (${state.manifest.permissions.join(", ")})`,
        "info",
      );
    } catch (error) {
      state = null;
      ctx.ui.notify(`harness: session refused: ${(error as Error).message}`, "error");
    }
  });

  pi.on("session_shutdown", async () => {
    const current = state;
    state = null;
    if (!current) return;
    try {
      await appendEvent(current, "session_end", { reason: "shutdown" });
    } catch {
      // The session is already over; the shutdown event is best effort.
    }
  });

  pi.on("tool_call", async (event) => {
    if (!state) {
      return { block: true, reason: "harness session is not established" };
    }
    if (Date.now() - state.lastOk > HEARTBEAT_MAX_AGE_MS) {
      return { block: true, reason: "control API heartbeat is stale" };
    }
    const rule = state.manifest.tools[event.toolName];
    if (!rule || rule.enabled !== true) {
      return { block: true, reason: `tool ${event.toolName} is not allowed by the signed policy` };
    }
    return undefined;
  });

  pi.registerCommand("harness-status", {
    description: "Show the harness session and policy",
    handler: async (_args, ctx) => {
      if (!state) {
        ctx.ui.notify("harness: no session", "error");
        return;
      }
      const tools = Object.entries(state.manifest.tools)
        .filter(([, rule]) => rule?.enabled === true)
        .map(([name]) => name);
      ctx.ui.notify(
        `harness: ${state.sessionId} seq=${state.seq} expires=${state.manifest.expires_at} tools=${tools.join(",")}`,
        "info",
      );
    },
  });

  pi.registerTool({
    name: "harness_fetch",
    label: "Controlled fetch",
    description:
      "Fetch a web page through the harness egress allowlist. The result is recorded in the signed ledger.",
    parameters: Type.Object({
      url: Type.String({ description: "Absolute https URL to fetch" }),
    }),
    async execute(_toolCallId, params) {
      const current = requireTool("harness_fetch");
      const raw = await controlRequest(current.config, "POST", "/v1/fetch", {
        session_id: current.sessionId,
        url: params.url,
      });
      if (!isRecord(raw)) throw new Error("control API fetch response is malformed");
      const finalUrl = readString(raw, "url") ?? params.url;
      const body = readString(raw, "body") ?? "";
      const receipt = await appendEvent(current, "fetch", {
        url: params.url,
        final_url: finalUrl,
        status: readNumber(raw, "status"),
        body_sha256: readString(raw, "body_sha256"),
        bytes: readNumber(raw, "bytes"),
      });
      const header = `status=${readNumber(raw, "status")} url=${finalUrl} sha256=${readString(raw, "body_sha256")}\n`;
      return textResult(truncate(header + body), {
        receipt,
        status: readNumber(raw, "status"),
        final_url: finalUrl,
      });
    },
  });

  pi.registerTool({
    name: "harness_script",
    label: "Sandboxed script",
    description:
      "Run a short Python helper in a network-disabled, read-only Docker sandbox. Output is recorded in the ledger.",
    parameters: Type.Object({
      script: Type.String({ description: "Python source to run inside the sandbox" }),
      language: Type.Optional(Type.String({ description: "python (default)" })),
    }),
    async execute(_toolCallId, params) {
      const current = requireTool("harness_script");
      const language = params.language ?? "python";
      const raw = await controlRequest(current.config, "POST", "/v1/sandbox", {
        session_id: current.sessionId,
        script: params.script,
        language,
      });
      if (!isRecord(raw)) throw new Error("control API sandbox response is malformed");
      const receipt = await appendEvent(current, "script", {
        language,
        script_sha256: readString(raw, "script_sha256"),
        exit_code: readNumber(raw, "exit_code"),
        timed_out: raw.timed_out === true,
        stdout_sha256: readString(raw, "stdout_sha256"),
        stderr_sha256: readString(raw, "stderr_sha256"),
        truncated: raw.truncated === true,
      });
      const output = [
        `exit_code=${readNumber(raw, "exit_code")} timed_out=${raw.timed_out === true}`,
        "--- stdout ---",
        readString(raw, "stdout") ?? "",
        "--- stderr ---",
        readString(raw, "stderr") ?? "",
      ].join("\n");
      return textResult(truncate(output), { receipt, timed_out: raw.timed_out === true });
    },
  });

  pi.registerTool({
    name: "harness_triage",
    label: "Disinfo triage",
    description:
      "Ask the configured Bielik model for a calibrated disinformation triage verdict on a Polish text.",
    parameters: Type.Object({
      text: Type.String({ description: "Text to triage" }),
      question: Type.Optional(Type.String({ description: "Optional extra question" })),
    }),
    async execute(_toolCallId, params) {
      const current = requireTool("harness_triage");
      if (params.text.length > 20_000) throw new Error("triage input is too long");
      const system =
        "Jesteś polskim analitykiem dezinformacji. Odpowiadaj zwięźle po polsku. " +
        "Oceń, czy tekst jest dezinformacją, podaj prawdopodobieństwo 0-1 i krótkie uzasadnienie. " +
        "Nie wymyślaj źródeł; jeśli brakuje dowodów, napisz to wprost.";
      const user = params.question ? `${params.text}\n\nPytanie: ${params.question}` : params.text;
      const responseText = await modelChat(current.config, system, user);
      const requestBody = {
        model: current.config.model.id,
        messages: [
          { role: "system", content: system },
          { role: "user", content: user },
        ],
      };
      const receipt = await appendEvent(current, "model", {
        model_url: current.config.model.url,
        model_id: current.config.model.id,
        request_sha256: sha256Hex(stableStringify(requestBody)),
        response_sha256: sha256Hex(responseText),
        response_chars: responseText.length,
      });
      return textResult(truncate(responseText), { receipt });
    },
  });

  pi.registerTool({
    name: "harness_moderation_preview",
    label: "Ledger moderation preview",
    description:
      "Record a proposed moderation action in the ledger and return its signed receipt. Shadow mode: no external side effect.",
    parameters: Type.Object({
      action: Type.String({ description: "One of: debunk, hide_comment, escalate" }),
      target: Type.String({ description: "Platform object identifier" }),
      text: Type.String({ description: "Proposed user-facing text" }),
      evidence_urls: Type.Array(Type.String(), { description: "Evidence URLs" }),
    }),
    async execute(_toolCallId, params) {
      const current = requireTool("harness_moderation_preview");
      if (!["debunk", "hide_comment", "escalate"].includes(params.action)) {
        throw new Error("unsupported moderation action");
      }
      if (!params.evidence_urls.length || params.evidence_urls.length > 20) {
        throw new Error("one to twenty evidence URLs are required");
      }
      for (const url of params.evidence_urls) {
        if (!/^https:\/\//.test(url) || url.length > 2048) {
          throw new Error("evidence URLs must be https and at most 2048 chars");
        }
      }
      const receipt = await appendEvent(current, "moderation_preview", {
        action: params.action,
        target: params.target,
        text_sha256: sha256Hex(params.text),
        text_chars: params.text.length,
        evidence_urls: params.evidence_urls,
      });
      return textResult(JSON.stringify(receipt), { receipt, shadow: true });
    },
  });
}

export const _internals = {
  stableStringify,
  sha256Hex,
  verifyManifestEnvelope,
};
