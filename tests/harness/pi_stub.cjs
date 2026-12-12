async function main() {
  const { createJiti } = require(process.env.JITI_ENTRY);
  const tsFile = process.env.TS_FILE;
  const jiti = createJiti(tsFile);
  const mod = jiti(tsFile);
  const tools = {};
  const handlers = {};
  const commands = {};
  const notifications = [];
  const pi = {
    registerTool: (tool) => {
      tools[tool.name] = tool;
    },
    registerCommand: (name, command) => {
      commands[name] = command;
    },
    on: (name, handler) => {
      handlers[name] = handler;
    },
  };
  mod.default(pi);
  const output = {
    tools: Object.keys(tools),
    commands: Object.keys(commands),
    handlers: Object.keys(handlers),
    gateWithoutSession: await handlers.tool_call({ toolName: "harness_fetch", input: {} }),
  };
  if (process.env.MANIFEST_FILE) {
    const fs = require("node:fs");
    const envelope = JSON.parse(fs.readFileSync(process.env.MANIFEST_FILE, "utf8"));
    const pem = fs.readFileSync(process.env.CONTROL_PUB, "utf8");
    output.manifestSession = mod._internals.verifyManifestEnvelope(envelope, pem).session_id;
  }
  if (process.env.MANIFEST_UNKNOWN) {
    const fs = require("node:fs");
    const envelope = JSON.parse(fs.readFileSync(process.env.MANIFEST_UNKNOWN, "utf8"));
    const pem = fs.readFileSync(process.env.CONTROL_PUB, "utf8");
    output.unknownToolNames = Object.keys(
      mod._internals.verifyManifestEnvelope(envelope, pem).tools,
    );
  }
  if (process.env.EXECUTE === "1") {
    const ctx = { ui: { notify: (message, level) => notifications.push({ message, level }) } };
    await handlers.session_start({ reason: "startup" }, ctx);
    output.notifications = notifications;
    if (process.env.CONCURRENT === "1") {
      const preview = (id, action) =>
        tools.harness_moderation_preview.execute(id, {
          action,
          target: `post-${id}`,
          text: "Do weryfikacji przez człowieka.",
          evidence_urls: ["https://example.com/evidence"],
        });
      const results = await Promise.all([
        preview("c1", "escalate"),
        preview("c2", "debunk"),
        preview("c3", "hide_comment"),
      ]);
      output.concurrent = results.map((item) => item.details.receipt);
      console.log(JSON.stringify(output));
      return;
    }
    const script = await tools.harness_script.execute("t1", { script: "print(2 + 2)" });
    output.scriptText = script.content[0].text;
    output.scriptReceipt = script.details.receipt;
    output.afterSessionGate = await handlers.tool_call({ toolName: "bash", input: {} });
    if (process.env.FETCH_URL) {
      const fetched = await tools.harness_fetch.execute("t2", { url: process.env.FETCH_URL });
      output.fetchText = fetched.content[0].text;
      output.fetchReceipt = fetched.details.receipt;
    }
    const moderation = await tools.harness_moderation_preview.execute("t3", {
      action: "debunk",
      target: "post-1",
      text: "To twierdzenie nie ma podstaw w źródłach.",
      evidence_urls: ["https://example.com/evidence"],
    });
    output.moderationReceipt = moderation.details.receipt;
  }
  console.log(JSON.stringify(output));
}

main().catch((error) => {
  console.error(String(error && error.stack ? error.stack : error));
  process.exit(1);
});
