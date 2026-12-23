import { spawn } from "node:child_process";
import { useEffect, useState } from "react";
import { Action, ActionPanel, List, Toast, showToast } from "@raycast/api";
import manifest from "../package.json";

interface Hit {
  title: string;
  url: string;
  host: string;
}

const DEBOUNCE_MS = 600;
// The first run also downloads the fetchira binary.
const TIMEOUT_MS = 300_000;
const MAX_OUTPUT = 1024 * 1024;
const EXTRA_PATH = "/opt/homebrew/bin:/usr/local/bin";
const env: NodeJS.ProcessEnv = {
  ...process.env,
  ...manifest.ai.mcp.env,
  PATH: process.env.PATH ? `${process.env.PATH}:${EXTRA_PATH}` : EXTRA_PATH,
};

function hostOf(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}

function errorLine(stderr: string): string | undefined {
  const lines = stderr.split(/\r?\n/).filter((line) => line.trim());
  // npm ends its own output with notices and a log path, and names the error first.
  return lines.findLast((line) => !line.startsWith("npm ")) ?? lines.find((line) => /^npm (error|ERR!)/.test(line));
}

function parseHits(output: string): Hit[] {
  const lines = output.split(/\r?\n/);
  const hits: Hit[] = [];
  for (let i = 0; i < lines.length; i++) {
    // Rows are numbered from 1 and separated by a blank line.
    const item = (i === 0 || lines[i - 1] === "") && /^(\d+)\. (.*)$/.exec(lines[i]);
    const row = /^ {3}(https?:\/\/\S+)\s*$/.exec(lines[i + 1] ?? "");
    if (item && row && Number(item[1]) === hits.length + 1) {
      hits.push({ title: item[2].trim() || row[1], url: row[1], host: hostOf(row[1]) });
    }
  }
  const sources = lines.lastIndexOf("Sources:");
  if (hits.length || sources < 0) return hits;
  // Synthesized answers end with a "Sources:" list of bare URLs instead of result rows.
  for (const line of lines.slice(sources + 1)) {
    const source = /^(\d+)\. (https?:\/\/\S+)$/.exec(line);
    if (source && Number(source[1]) === hits.length + 1) {
      hits.push({ title: source[2], url: source[2], host: hostOf(source[2]) });
    }
  }
  return hits;
}

function runSearch(query: string, done: (err: Error | null, stdout: string) => void): () => void {
  const child = spawn("npx", ["-y", `fetchira@${manifest.version}`, "search", "--max", "10", "--", query], {
    env,
    detached: true,
  });
  let stdout = "";
  let stderr = "";
  let running = true;

  const finish = (err: Error | null) => {
    if (!running) return;
    running = false;
    clearTimeout(timer);
    done(err, stdout);
  };
  const stop = (reason: string) => {
    if (!running) return;
    try {
      // A signal to npx alone leaves the fetchira process it started running.
      if (child.pid) process.kill(-child.pid);
    } catch {
      // The group has already exited.
    }
    finish(new Error(reason));
  };
  const timer = setTimeout(() => stop("The search timed out."), TIMEOUT_MS);

  child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
    stdout += chunk;
    if (stdout.length > MAX_OUTPUT) stop("The search returned too much output.");
  });
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    stderr += chunk;
    if (stderr.length > MAX_OUTPUT) stop("The search returned too much output.");
  });
  child.on("error", (err: NodeJS.ErrnoException) =>
    finish(
      err.code === "ENOENT"
        ? new Error(
            "npx not found. Raycast cannot see Node.js from nvm, fnm or Volta; install it from nodejs.org or Homebrew.",
          )
        : err,
    ),
  );
  child.on("close", (code) =>
    finish(code === 0 ? null : new Error(errorLine(stderr) ?? `npx exited with code ${code}.`)),
  );

  return () => stop("The search was cancelled.");
}

export default function Command() {
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<Hit[]>([]);
  const [isLoading, setIsLoading] = useState(false);

  const trimmed = query.trim();

  useEffect(() => {
    if (!trimmed) {
      setHits([]);
      setIsLoading(false);
      return;
    }

    let cancel: (() => void) | undefined;
    let cancelled = false;
    setIsLoading(true);

    const timer = setTimeout(() => {
      cancel = runSearch(trimmed, (err, stdout) => {
        if (cancelled) return;
        setIsLoading(false);
        if (err) {
          setHits([]);
          void showToast({ style: Toast.Style.Failure, title: "Search Failed", message: err.message });
          return;
        }
        setHits(parseHits(stdout));
      });
    }, DEBOUNCE_MS);

    return () => {
      cancelled = true;
      clearTimeout(timer);
      cancel?.();
    };
  }, [trimmed]);

  return (
    <List
      isLoading={isLoading}
      onSearchTextChange={setQuery}
      searchBarPlaceholder="Search the web with Fetchira..."
      throttle
    >
      {!trimmed ? (
        <List.EmptyView title="Search Web" description="Type a query to search with Fetchira." />
      ) : (
        hits.map((hit, index) => (
          <List.Item
            key={`${hit.url}-${index}`}
            title={hit.title}
            subtitle={hit.host}
            actions={
              <ActionPanel>
                <Action.OpenInBrowser url={hit.url} />
                <Action.CopyToClipboard title="Copy URL" content={hit.url} />
              </ActionPanel>
            }
          />
        ))
      )}
    </List>
  );
}
