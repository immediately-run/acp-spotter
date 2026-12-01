// A real ACP client driving `acp-spotter connect` as its agent (SPT-10): the official
// TypeScript SDK's client (`@agentclientprotocol/sdk`), as ACP's TypeScript clients use it.
// Run by `tests/connect.rs` when ACP_SDK_DIR names a directory where the SDK is installed.
//
// node acp-sdk.mjs <acp-spotter> <url> <token command>
import { createRequire } from "node:module";
import { spawn } from "node:child_process";
import { Readable, Writable } from "node:stream";
import path from "node:path";

const [spotter, url, tokenCommand] = process.argv.slice(2);
const require = createRequire(path.join(process.env.ACP_SDK_DIR, "package.json"));
const acp = await import(require.resolve("@agentclientprotocol/sdk"));

const bridge = spawn(spotter, ["connect", url, "--token-command", tokenCommand], {
  stdio: ["pipe", "pipe", "inherit"],
});
const stream = acp.ndJsonStream(Writable.toWeb(bridge.stdin), Readable.toWeb(bridge.stdout));

let text = "";
const app = acp
  .client({ name: "spotter-sdk-check" })
  .onNotification(acp.methods.client.session.update, ({ params }) => {
    const u = params.update;
    if (u.sessionUpdate === "agent_message_chunk" && u.content.type === "text") text += u.content.text;
  });

const result = await app.connectWith(stream, async (ctx) => {
  const init = await ctx.request(acp.methods.agent.initialize, {
    protocolVersion: acp.PROTOCOL_VERSION,
    clientCapabilities: { fs: { readTextFile: true, writeTextFile: true }, terminal: true },
  });
  const session = await ctx.request(acp.methods.agent.session.new, { cwd: process.cwd(), mcpServers: [] });
  const prompt = await ctx.request(acp.methods.agent.session.prompt, {
    sessionId: session.sessionId,
    prompt: [{ type: "text", text: "from the SDK client" }],
  });
  return { protocolVersion: init.protocolVersion, sessionId: session.sessionId, stopReason: prompt.stopReason };
});
console.log(JSON.stringify({ ...result, text }));
bridge.stdin.end();
process.exit(0);
