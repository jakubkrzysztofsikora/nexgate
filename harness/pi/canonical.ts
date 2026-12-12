/**
 * Canonical JSON, manifest verification and fingerprints shared by the Pi harness.
 *
 * This module deliberately has no Pi dependencies so it can be unit-tested with jiti.
 */
import * as crypto from "node:crypto";

export type ToolRule = { enabled?: unknown; per_minute?: unknown };

export type Manifest = {
  session_id: string;
  genesis_hash: string;
  expires_at: string;
  permissions: string[];
  tools: Record<string, ToolRule>;
};

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function stableStringify(value: unknown): string {
  if (value === null || typeof value !== "object") {
    const encoded = JSON.stringify(value);
    if (encoded === undefined) throw new Error("value is not JSON-serializable");
    return encoded;
  }
  if (Array.isArray(value)) {
    return `[${value.map((item) => stableStringify(item)).join(",")}]`;
  }
  const record = value as Record<string, unknown>;
  const keys = Object.keys(record).sort();
  return `{${keys.map((key) => `${JSON.stringify(key)}:${stableStringify(record[key])}`).join(",")}}`;
}

export function sha256Hex(value: string): string {
  return crypto.createHash("sha256").update(value, "utf8").digest("hex");
}

export function publicKeyFingerprint(pem: string): string {
  const key = crypto.createPublicKey(pem);
  const der = key.export({ type: "spki", format: "der" });
  return crypto.createHash("sha256").update(der).digest("hex");
}

const KNOWN_TOOLS = new Set([
  "harness_fetch",
  "harness_script",
  "harness_triage",
  "harness_filter",
  "harness_moderation_preview",
]);

function parseManifest(raw: Record<string, unknown>): Manifest {
  const session = raw.session_id;
  const genesis = raw.genesis_hash;
  const expires = raw.expires_at;
  const permissions = raw.permissions;
  const tools = raw.tools;
  if (typeof session !== "string" || !session.startsWith("hs-")) {
    throw new Error("manifest session_id is invalid");
  }
  if (typeof genesis !== "string" || genesis.length < 32) {
    throw new Error("manifest genesis_hash is invalid");
  }
  if (typeof expires !== "string") throw new Error("manifest expires_at is invalid");
  if (!Array.isArray(permissions) || !permissions.every((item) => typeof item === "string")) {
    throw new Error("manifest permissions are invalid");
  }
  if (!isRecord(tools)) throw new Error("manifest tools are invalid");
  const parsedTools: Record<string, ToolRule> = {};
  for (const [name, rule] of Object.entries(tools)) {
    if (!isRecord(rule)) throw new Error(`manifest rule for ${name} is invalid`);
    // The extension never accepts a tool outside its audited catalog, even if the
    // control key signs one.
    if (KNOWN_TOOLS.has(name)) {
      parsedTools[name] = { enabled: rule.enabled, per_minute: rule.per_minute };
    }
  }
  return {
    session_id: session,
    genesis_hash: genesis,
    expires_at: expires,
    permissions,
    tools: parsedTools,
  };
}

export function verifyManifestEnvelope(envelope: unknown, controlKeyPem: string): Manifest {
  if (!isRecord(envelope) || !isRecord(envelope.manifest) || typeof envelope.signature !== "string") {
    throw new Error("manifest envelope is malformed");
  }
  const rawManifest = envelope.manifest;
  const signature = Buffer.from(envelope.signature, "base64");
  const controlFingerprint = publicKeyFingerprint(controlKeyPem);
  if (envelope.key_fingerprint !== controlFingerprint) {
    throw new Error("manifest was not signed by the pinned control key");
  }
  if (!crypto.verify(null, Buffer.from(stableStringify(rawManifest), "utf8"), controlKeyPem, signature)) {
    throw new Error("manifest signature is invalid");
  }
  const manifest = parseManifest(rawManifest);
  const expires = Date.parse(manifest.expires_at);
  if (!Number.isFinite(expires) || expires <= Date.now()) {
    throw new Error("manifest has expired");
  }
  return manifest;
}
