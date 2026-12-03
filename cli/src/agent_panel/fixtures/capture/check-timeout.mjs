// Checks an MCP client-timeout capture (drive.mjs with MCP_TIMEOUT_S) against
// what the panel service assumes before it lets a backend version keep its
// process between turns (GENERATION_REUSE and client_timed_out in
// ../../service.rs): the slow chrome_use call is closed as a failed tool with
// the error text client_timed_out matches, before the turn's terminal event;
// the turn itself completes; the late reply never reopens the call; and a
// second turn on the same process works.
// Usage: node check-timeout.mjs <claude|codex> <stdout.jsonl> <mcp.jsonl>
// Prints a JSON verdict; exits 1 when a required check fails.
import { readFileSync } from "node:fs";

const [backend, stdoutPath, mcpPath] = process.argv.slice(2);
const read = (path) =>
  readFileSync(path, "utf8").split("\n").filter((l) => l.trim()).map((l) => { try { return JSON.parse(l); } catch { return null; } });
const lines = read(stdoutPath);
const log = read(mcpPath).filter(Boolean);
const checks = [];
const check = (name, ok, detail) => checks.push({ name, ok: Boolean(ok), ...(detail === undefined ? {} : { detail }) });
const indexOf = (f, from = 0) => { for (let i = from; i < lines.length; i++) if (lines[i] && f(lines[i])) return i; return -1; };

let version = null, closed = -1, terminal = -1, callId = null, error = null;
if (backend === "codex") {
  // codex_version in backend.rs: "<client>/<version> (...)" in initialize's userAgent.
  const init = lines.find((v) => v?.id === 1 && v.result);
  version = init?.result?.userAgent?.split(/\s+/)[0]?.split("/")[1] || null;
  closed = indexOf((v) => v.method === "item/completed" && v.params?.item?.tool === "chrome_use_wait");
  const item = lines[closed]?.params?.item;
  callId = item?.id ?? null;
  error = item?.error?.message ?? null;
  check("the timed-out call is closed as failed", item?.status === "failed", item?.status);
  check('its error says "timed out awaiting tools/call"', String(error).includes("timed out awaiting tools/call"), error);
  terminal = indexOf((v) => v.method === "turn/completed");
  check("the turn completes", lines[terminal]?.params?.turn?.status === "completed", lines[terminal]?.params?.turn?.status);
  const second = indexOf((v) => v.method === "turn/completed", terminal + 1);
  check("a second turn on the same process completes", lines[second]?.params?.turn?.status === "completed");
} else if (backend === "claude") {
  version = lines.find((v) => v?.type === "system" && v.subtype === "init")?.claude_code_version ?? null;
  for (const v of lines)
    if (v?.type === "assistant")
      for (const block of v.message?.content ?? [])
        if (block.type === "tool_use" && block.name === "mcp__chrome_use__chrome_use_wait") callId = block.id;
  closed = indexOf((v) => v.type === "user" && (v.message?.content ?? []).some?.((b) => b.tool_use_id === callId));
  const block = (lines[closed]?.message?.content ?? []).find((b) => b.tool_use_id === callId);
  const text = typeof block?.content === "string" ? block.content : JSON.stringify(block?.content ?? null);
  error = text;
  check("the timed-out call is closed as an error", block?.is_error === true);
  check('its error says "timed out after"', text.includes("timed out after"), text);
  terminal = indexOf((v) => v.type === "result");
  check("the turn completes", lines[terminal]?.subtype === "success", lines[terminal]?.subtype);
  const second = indexOf((v) => v.type === "result", terminal + 1);
  check("a second turn on the same process completes", lines[second]?.subtype === "success");
} else {
  console.error("usage: node check-timeout.mjs <claude|codex> <stdout.jsonl> <mcp.jsonl>");
  process.exit(2);
}
check("the backend reports its version", typeof version === "string" && version.length > 0 && version.length <= 64, version);
check("the call is closed before the turn ends", closed >= 0 && terminal > closed, { closed, terminal });
check(
  "nothing after the turn end mentions the call again",
  callId && terminal >= 0 && lines.slice(terminal + 1).every((v) => !JSON.stringify(v).includes(callId)),
  callId,
);

// The stub log: when the call came in, whether the client cancelled it, when
// the turn ended and when the stub answered (one clock, one file in order).
const at = (f) => log.findIndex(f);
const call = at((e) => e.direction === "in" && e.value?.params?.name === "chrome_use_wait");
const id = log[call]?.value?.id;
const cancelled = at((e) => e.direction === "in" && e.value?.method === "notifications/cancelled" && e.value?.params?.requestId === id);
const turnEnded = at((e) => e.direction === "driver" && e.value === "turn ended (turn)");
const reply = at((e) => e.direction === "out" && e.value?.id === id);
check("the stub saw the slow call before the turn ended", call >= 0 && turnEnded > call);
const ms = (i) => (i >= 0 ? log[i].at - log[call].at : null);
const timing = { cancelledAfterMs: ms(cancelled), turnEndedAfterMs: ms(turnEnded), replyAfterMs: ms(reply) };
// Informational: whether the turn ended while the MCP server still ran the
// call. Either way client_timed_out retires the generation; the check above is
// what the reuse rule depends on.
const turnEndedFirst = turnEnded >= 0 && (reply < 0 || turnEnded < reply);
const ok = checks.every((c) => c.ok);
console.log(JSON.stringify({ backend, version, ok, checks, cancelled: cancelled >= 0, turnEndedWhileCallRan: turnEndedFirst, timing, error }, null, 2));
process.exit(ok ? 0 : 1);
