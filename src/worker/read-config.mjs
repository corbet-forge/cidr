// Resolve a wrangler configuration using wrangler's own reader so that
// environment inheritance is exactly wrangler's. Written to a temporary file
// by cidr and run with cwd = the program directory.
//
// Arguments: <config> <env>
// Environment: CIDR_WRANGLER_MODULE (fallback module path when the
// repository's package.json cannot resolve "wrangler").
import { createRequire } from "node:module";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const config = process.argv[2] ?? "wrangler.toml";
const envArg = process.argv[3];
const env = envArg ? envArg : undefined;

const require = createRequire(join(process.cwd(), "package.json"));
let modulePath;
try {
  modulePath = require.resolve("wrangler");
} catch (error) {
  const fallback = process.env.CIDR_WRANGLER_MODULE;
  if (!fallback) throw error;
  modulePath = fallback;
}

const mod = await import(pathToFileURL(modulePath).href);
const readConfig = mod.unstable_readConfig ?? mod.default?.unstable_readConfig;
if (typeof readConfig !== "function") {
  throw new Error("wrangler does not export unstable_readConfig");
}
const resolved = readConfig({ config, env }, {});
process.stdout.write(JSON.stringify(resolved) + "\n");
