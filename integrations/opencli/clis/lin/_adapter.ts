/**
 * Shared OpenCLI adapter helper for Lin (`lin` pipe database engine + Code Mode + MCP).
 *
 * Compatible with `@jackwener/opencli` (`~/.opencli/clis/lin/*.ts` or `OPENCLI_CLI_DIR`)
 * and zero-install standalone import.
 */
import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export interface OpenCliArgDef {
  name: string;
  type?: "string" | "int" | "float" | "bool";
  required?: boolean;
  positional?: boolean;
  short?: string;
  default?: unknown;
  help?: string;
}

export interface OpenCliAdapterConfig<TArgs = Record<string, unknown>> {
  site: string;
  name: string;
  description: string;
  browser?: boolean;
  args?: OpenCliArgDef[];
  columns?: string[];
  func: (ctx: { args: TArgs }) => Promise<unknown>;
}

export function defineOpenCliAdapter<TArgs = Record<string, unknown>>(
  config: OpenCliAdapterConfig<TArgs>,
): OpenCliAdapterConfig<TArgs> {
  return config;
}

export function resolveRepoRoot(): string | undefined {
  const envRoot = process.env.LIN_ROOT?.trim();
  if (envRoot && fs.existsSync(path.join(envRoot, "Cargo.toml"))) {
    return envRoot;
  }
  const here = path.dirname(fileURLToPath(import.meta.url));
  const candidate = path.resolve(here, "../../..");
  if (fs.existsSync(path.join(candidate, "Cargo.toml"))) {
    return candidate;
  }
  return undefined;
}

export function resolveLinBinary(): string {
  const explicit = process.env.LIN_BIN?.trim();
  if (explicit && fs.existsSync(explicit)) {
    return explicit;
  }
  const root = resolveRepoRoot();
  const exe = process.platform === "win32" ? "lin.exe" : "lin";
  if (root) {
    for (const rel of [path.join("target", "release", exe), path.join("target", "debug", exe)]) {
      const candidate = path.join(root, rel);
      if (fs.existsSync(candidate)) {
        return candidate;
      }
    }
  }
  return exe;
}

export async function runLinJson<T = Record<string, unknown>>(
  cliArgs: string[],
  dataDir?: string,
  cold?: boolean,
  timeoutMs = 60_000,
): Promise<T> {
  const bin = resolveLinBinary();
  const cwd = resolveRepoRoot() ?? process.cwd();
  const prefix: string[] = ["--json-errors"];
  if (dataDir) prefix.push("--data", dataDir);
  if (cold) prefix.push("--cold");
  const suffix = cliArgs.includes("--compact") ? cliArgs : [...cliArgs, "--compact"];
  const finalArgs = [...prefix, ...suffix];

  return new Promise<T>((resolve, reject) => {
    execFile(
      bin,
      finalArgs,
      {
        cwd,
        timeout: timeoutMs,
        maxBuffer: 16 * 1024 * 1024,
        env: process.env,
      },
      (err, stdout, stderr) => {
        const trimmed = stdout.trim();
        if (trimmed.length > 0) {
          try {
            const parsed = JSON.parse(trimmed) as Record<string, unknown>;
            if (parsed.ok === false) {
              const errObj = (parsed.error ?? {}) as Record<string, unknown>;
              reject(new Error(String(errObj.message ?? "lin exited with error")));
              return;
            }
            resolve(parsed as T);
            return;
          } catch {
            // Fall through to stderr / error handling.
          }
        }
        if (err) {
          reject(new Error(`lin command failed: ${stderr.trim() || err.message}`));
          return;
        }
        reject(new Error(`lin returned non-JSON output: ${trimmed.slice(0, 240)}`));
      },
    );
  });
}
