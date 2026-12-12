// Codemark live agent bridge for pi (experimental).
//
// On session start this listens on a Unix socket of its own and registers it
// with `codemark agent register --address`, so codemark pushes comments to pi
// the way it pushes them to a Claude Code session's inbox: one JSON frame
// per line, `{"type":"user","message":{"role":"user","content":"..."}}`.
// Each one becomes a follow-up user message; pi answers with the command the
// message spells out, or the `codemark_reply` tool. The session ends with
// the socket.
//
// Install: `codemark agent setup pi` (or copy this directory to
// ~/.pi/agent/extensions/codemark/). Set CODEMARK_BIN if `codemark` is not
// on PATH.

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { createServer, type Server } from "node:net";
import { chmodSync, mkdirSync, rmSync } from "node:fs";
import { join } from "node:path";

const CODEMARK = process.env.CODEMARK_BIN ?? "codemark";

/// A private directory for this user's agent sockets: the socket carries no
/// token, so its directory's permissions are what keep other users out.
function socketPath(kind: string): string {
  const dir = `/tmp/codemark-${process.getuid?.() ?? "user"}`;
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  chmodSync(dir, 0o700);
  return join(dir, `${kind}-${process.pid}.sock`);
}

/// Serve inbox frames on `path`, handing each user message's text to `deliver`.
function serveInbox(path: string, deliver: (text: string) => void): Server {
  rmSync(path, { force: true });
  const server = createServer((conn) => {
    let buffer = "";
    conn.setEncoding("utf8");
    conn.on("error", () => {});
    const take = (line: string) => {
      if (!line.trim()) return;
      try {
        const frame = JSON.parse(line);
        const content = frame?.message?.content;
        if (frame?.type === "user" && typeof content === "string") deliver(content);
      } catch {}
    };
    conn.on("data", (chunk: string) => {
      buffer += chunk;
      let nl: number;
      while ((nl = buffer.indexOf("\n")) >= 0) {
        take(buffer.slice(0, nl));
        buffer = buffer.slice(nl + 1);
      }
    });
    conn.on("end", () => take(buffer));
  });
  return server;
}

/// Listen on `path`; rejects if the socket can't be bound, so a failed
/// bridge doesn't hold up the session's start.
function listen(server: Server, path: string): Promise<void> {
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(path, () => {
      server.off("error", reject);
      server.on("error", (err) => console.error(`[codemark] inbox socket failed: ${err.message}`));
      resolve();
    });
  });
}

export default function (pi: ExtensionAPI) {
  let server: Server | undefined;
  let socket: string | undefined;
  let sessionId: string | undefined;
  let cwd = process.cwd();

  const stop = () => {
    server?.close();
    if (socket) rmSync(socket, { force: true });
    server = undefined;
    socket = undefined;
    sessionId = undefined;
  };

  pi.on("session_start", async (_event, ctx) => {
    cwd = ctx.cwd;
    stop();
    const path = socketPath("pi");
    // Registering sends what was queued for pi before it prints the session
    // id the codemark tools sign with: hold those comments until it has.
    let registering = true;
    const held: string[] = [];
    const forward = (text: string) => pi.sendUserMessage(text, { deliverAs: "followUp" });
    const release = () => {
      registering = false;
      for (const text of held.splice(0)) forward(text);
    };
    const s = serveInbox(path, (text) => (registering ? held.push(text) : forward(text)));
    try {
      await listen(s, path);
    } catch (err: any) {
      // No socket, no bridge: pi runs on without it.
      console.error(`[codemark] inbox socket failed: ${err?.message ?? err}`);
      s.close();
      return;
    }
    server = s;
    socket = path;
    // Registering also sends whatever was already queued for pi.
    const args = ["agent", "register", "--kind", "pi", "--label", "pi", "--address", path, "--pid", String(process.pid)];
    try {
      const r = await pi.exec(CODEMARK, args, { cwd });
      if (r.code !== 0) throw new Error(r.stderr || r.stdout);
      sessionId = r.stdout.trim().split("\n").pop();
    } catch (err: any) {
      // A missing binary or a repo without codemark: no bridge, pi runs on.
      console.error(`[codemark] bridge could not register (${CODEMARK}): ${err?.message ?? err}`);
      stop();
    } finally {
      // Anything already sent still reaches pi; its text says how to answer.
      release();
    }
  });

  pi.on("session_shutdown", async () => stop());
  process.on("exit", () => {
    if (socket) rmSync(socket, { force: true });
  });

  const run = async (args: string[], signal?: AbortSignal) => {
    if (!sessionId) throw new Error("codemark bridge is not connected (is codemark initialised here?)");
    const r = await pi.exec(CODEMARK, [...args, "--created-by", "pi", "--session", sessionId], { cwd, signal });
    if (r.code !== 0) throw new Error(r.stderr || r.stdout);
    return { content: [{ type: "text" as const, text: r.stdout }], details: {} };
  };

  pi.registerTool({
    name: "codemark_reply",
    label: "Codemark reply",
    description:
      "Answer a codemark comment thread. Use the thread_id and delivery_id from the codemark message; later comments on the thread stay open for you.",
    parameters: Type.Object({
      thread_id: Type.String(),
      body: Type.String(),
      delivery_id: Type.Optional(Type.String()),
    }),
    async execute(_id, params, signal) {
      const delivery = params.delivery_id ? ["--delivery", params.delivery_id] : [];
      // `--body=…` keeps a body that starts with `-` a value.
      return run(["comment", "reply", params.thread_id, `--body=${params.body}`, ...delivery], signal);
    },
  });

  pi.registerTool({
    name: "codemark_comment",
    label: "Codemark comment",
    description:
      "Comment on a codemark bookmark, optionally on one node inside it (range: 42, 42-67 or 10:5-12:20), as a live thread the user can answer.",
    parameters: Type.Object({
      bookmark_id: Type.String(),
      body: Type.String(),
      range: Type.Optional(Type.String()),
    }),
    async execute(_id, params, signal) {
      const range = params.range ? ["--range", params.range] : [];
      return run(["comment", "add", params.bookmark_id, `--body=${params.body}`, ...range], signal);
    },
  });
}
