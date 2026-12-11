// Codemark live agent bridge for opencode (experimental).
//
// Listens on a Unix socket of its own and registers it with
// `codemark agent register --address`, so codemark pushes comments to
// opencode the way it pushes them to a Claude Code session's inbox: one JSON
// frame per line, `{"type":"user","message":{"role":"user","content":"..."}}`.
// Each one is prompted into the session in use (the last one that got a
// message, else the most recently updated one), which answers with the
// command the message spells out. The session ends with the socket.
//
// Install: `codemark agent setup opencode` (writes this file to
// .opencode/plugins/codemark.ts). Set CODEMARK_BIN if `codemark` is not on
// PATH.

import type { Plugin } from "@opencode-ai/plugin";
import { execFile } from "node:child_process";
import { chmodSync, mkdirSync, rmSync } from "node:fs";
import { createServer } from "node:net";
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

export const CodemarkPlugin: Plugin = async ({ client, directory }) => {
  // The opencode session comments go to, once one is known.
  let current: string | undefined;
  const waiting: string[] = [];

  const latestSession = async (): Promise<string | undefined> => {
    const r = await client.session.list({ query: { directory } });
    const top = (r.data ?? [])
      .filter((s) => !s.parentID)
      .sort((a, b) => b.time.updated - a.time.updated)[0];
    return top?.id;
  };

  const prompt = (id: string, text: string) =>
    client.session.promptAsync({ path: { id }, body: { parts: [{ type: "text", text }] } });

  const deliver = async (text: string) => {
    const id = current ?? (await latestSession().catch(() => undefined));
    if (!id) {
      // No session yet: the first message the user sends picks one.
      waiting.push(text);
      return;
    }
    await prompt(id, text).catch((err) => console.error(`[codemark] prompt failed: ${err}`));
  };

  const path = socketPath("opencode");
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
        if (frame?.type === "user" && typeof content === "string") void deliver(content);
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
  server.on("error", (err) => console.error(`[codemark] inbox socket failed: ${err.message}`));
  await new Promise<void>((resolve) => server.listen(path, () => resolve()));
  process.on("exit", () => rmSync(path, { force: true }));

  // Registering also sends whatever was already queued for opencode.
  const args = ["agent", "register", "--kind", "opencode", "--label", "opencode", "--address", path, "--pid", String(process.pid)];
  execFile(CODEMARK, args, { cwd: directory }, (err, _stdout, stderr) => {
    if (err) {
      // A missing binary or a repo without codemark: no bridge, opencode runs on.
      console.error(`[codemark] bridge could not register (${CODEMARK}): ${stderr || err.message}`);
      server.close();
      rmSync(path, { force: true });
    }
  });

  return {
    "chat.message": async (input) => {
      current = input.sessionID;
      for (const text of waiting.splice(0)) await prompt(current, text).catch(() => {});
    },
  };
};
