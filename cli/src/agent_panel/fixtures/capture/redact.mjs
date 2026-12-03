// Turns a raw capture into a committed fixture: drops user hook chatter,
// trims catalogs that only reflect the capturing machine (commands, skills,
// plugins, model lists, Codex config), and redacts account identity, host
// names and home/scratch paths. Usage: node redact.mjs <in.jsonl> <out.jsonl>
import { readFileSync, writeFileSync } from "node:fs";
import { homedir, hostname, userInfo } from "node:os";

const [input, output] = process.argv.slice(2);
const TRIMMED = "<trimmed: capture-machine catalog>";
const trim = (object, keys) => {
  for (const key of keys) if (object && key in object) object[key] = TRIMMED;
};
const lines = [];
for (const raw of readFileSync(input, "utf8").split("\n")) {
  if (!raw.trim()) continue;
  let value;
  try { value = JSON.parse(raw); } catch { lines.push(raw); continue; }
  // User-configured hooks are not part of the protocol under test.
  if (value.type === "system" && /^hook_/.test(value.subtype ?? "")) continue;
  if (/^hook\//.test(value.method ?? "")) continue;
  if (value.type === "control_response") {
    const r = value.response?.response;
    trim(r, ["commands", "agents", "models", "available_output_styles"]);
    if (r?.account) r.account = { email: "user@example.invalid", organization: "<redacted>", subscriptionType: r.account.subscriptionType, apiProvider: r.account.apiProvider };
  }
  if (value.type === "system" && value.subtype === "init")
    trim(value, ["slash_commands", "skills", "plugins", "agents", "plugin_errors", "memory_paths"]);
  // Codex config/read reply (id 2 in drive.mjs) carries the whole user config.
  if (value.result?.config && value.id !== undefined) value.result = { config: TRIMMED };
  // ACP session/new: keep each option's current value, drop the catalog.
  for (const option of value.result?.configOptions ?? []) if (Array.isArray(option.options)) option.options = TRIMMED;
  if (value.method === "remoteControl/status/changed") {
    value.params.serverName = "host.local";
    value.params.installationId = "00000000-0000-4000-8000-000000000000";
  }
  // Codex: the capturing machine's own MCP server names (the driver disables
  // them, as the panel does) and its warnings about local config and plugins.
  const servers = value.params?.config?.mcp_servers;
  if (value.method === "thread/start" && servers) {
    let n = 0;
    value.params.config.mcp_servers = Object.fromEntries(
      Object.entries(servers).map(([name, entry]) => [name === "chrome_use" ? name : `user-server-${++n}`, entry]),
    );
  }
  if (value.method === "mcpServer/startupStatus/updated" && value.params && value.params.name !== "chrome_use") {
    value.params.name = "user-server";
    if (value.params.error) value.params.error = "<redacted: capture-machine server>";
    if (value.params.failureReason) value.params.failureReason = "<redacted: capture-machine server>";
  }
  if (value.method === "warning" && value.params?.message) value.params.message = "<redacted: capture-machine warning>";
  if (value.method === "configWarning" && value.params) {
    value.params.summary = "<redacted: capture-machine warning>";
    value.params.details = null;
  }
  if (value.method === "account/rateLimits/updated" && value.params?.rateLimits?.credits)
    value.params.rateLimits.credits.balance = "0";
  lines.push(JSON.stringify(value));
}
// Paths of this capture run (scripts/verify-backend-reuse.sh sets them), and
// this machine's home, user and host names.
const escape = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const local = [];
if (process.env.REDACT_WORK) local.push([process.env.REDACT_WORK, "/WORK"]);
if (process.env.REDACT_CAPTURE) local.push([process.env.REDACT_CAPTURE, "/CAPTURE"]);
local.push([homedir(), "/Users/USER"]);
const host = hostname().replace(/\.local$/, "");
let text = lines.join("\n");
// A short host name would also match inside ids; those are left alone.
if (host.length >= 4) text = text.replace(new RegExp(`\\b${escape(host)}(\\.local)?\\b`, "g"), "host.local");
// Each path also as Claude spells it in project folder names (`/` and `.` as `-`).
for (const [path, placeholder] of local)
  for (const form of new Set([path, path.replace(/^\/private\//, "/"), path.replace(/^\/(tmp|var)\//, "/private/$1/")]))
    for (const [variant, to] of [[form, placeholder], [form.replace(/[/.]/g, "-"), placeholder.replace(/\//g, "-")]])
      text = text.split(variant).join(to);
text = text
  .replace(new RegExp(`/Users/${escape(userInfo().username)}\\b`, "g"), "/Users/USER")
  .replace(/[A-Za-z0-9._%+-]+@gmail\.com/g, "user@example.invalid")
  .replace(/\/private\/tmp\/claude-[^"\\\s]*?\/scratchpad\/[A-Za-z0-9_-]+/g, "/WORK")
  .replace(/\/Users\/leo\/fixture-capture\/out/g, "/WORK")
  .replace(/\/Users\/leo\/fixture-capture/g, "/CAPTURE")
  .replace(/-private-tmp-claude-[^/"\\\s]*?-scratchpad-[A-Za-z0-9_]+-/g, "-WORK-")
  .replace(/\/Users\/leo\b/g, "/Users/USER")
  .replace(/leos-MacBook-Pro\.local/g, "host.local");
writeFileSync(output, text + "\n");
