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
import { createServer, type Server } from "node:net";
import { randomUUID } from "node:crypto";
import { join } from "node:path";

const CODEMARK = process.env.CODEMARK_BIN ?? "codemark";

/// A private directory for this user's agent sockets: the socket carries no
/// token, so its directory's permissions are what keep other users out.
/// One per plugin instance: opencode loads the plugin once per directory,
/// possibly several in one process.
function socketPath(kind: string): string {
  const dir = `/tmp/codemark-${process.getuid?.() ?? "user"}`;
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  chmodSync(dir, 0o700);
  return join(dir, `${kind}-${process.pid}-${randomUUID().slice(0, 8)}.sock`);
}

/// Listen on `path`; rejects if the socket can't be bound, so a failed
/// bridge doesn't hold up opencode's startup.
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

  // The SDK reports a failed request in `error` rather than throwing.
  const prompt = async (id: string, text: string) => {
    const r = await client.session.promptAsync({ path: { id }, body: { parts: [{ type: "text", text }] } });
    if (r.error) throw new Error(JSON.stringify(r.error));
  };

  // codemark marks a comment delivered once it is written to the socket, and
  // never sends it again: until opencode takes it, it stays queued here. A
  // failed prompt is retried shortly, and on the next message the user sends.
  let flushing = false;
  let retry: ReturnType<typeof setTimeout> | undefined;
  const flush = async () => {
    if (flushing || waiting.length === 0) return;
    flushing = true;
    try {
      // No session yet: the first message the user sends picks one.
      // `chat.message` may set `current` while the lookup runs; it wins.
      const latest = current ? undefined : await latestSession().catch(() => undefined);
      const id = current ?? latest;
      if (!id) return;
      while (waiting.length > 0) {
        await prompt(id, waiting[0]);
        waiting.shift();
      }
    } catch (err) {
      console.error(`[codemark] prompt failed, retrying: ${err}`);
      retry ??= setTimeout(() => {
        retry = undefined;
        void flush();
      }, 5000);
      retry.unref?.();
    } finally {
      flushing = false;
    }
    // A `chat.message` that came while this ran found it busy: catch up.
    if (current && waiting.length > 0 && !retry) void flush();
  };

  const deliver = (text: string) => {
    waiting.push(text);
    void flush();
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
  try {
    await listen(server, path);
  } catch (err: any) {
    // No socket, no bridge: opencode starts without it.
    console.error(`[codemark] inbox socket failed: ${err?.message ?? err}`);
    server.close();
    return {};
  }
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
      await flush();
    },
  };
};
