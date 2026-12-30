#!/usr/bin/env node
// Sign release files with the update key in Bitwarden Secrets Manager:
//
//   node scripts/sign-release.mjs <release_sign binary> <version> <file>...
//
// The key goes from Bitwarden into the signer's stdin. It is never printed or
// written to disk. Needs the infra repo (GN_INFRA_DIR) and the token file of
// GN_BWS_AGENT, infra-mini by default.
import { spawnSync } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const NAME = "gn-drive__UPDATE_SIGNING_KEY";

function fail(message) {
  console.error(`sign-release: ${message}`);
  process.exit(1);
}

const [signer, version, ...files] = process.argv.slice(2);
if (files.length === 0) fail("usage: sign-release.mjs <release_sign binary> <version> <file>...");

const infra = process.env.GN_INFRA_DIR || path.join(os.homedir(), "Github/gnasdev/infra");
const { listed, readToken, tokenFile } = await import(
  pathToFileURL(path.join(infra, "scripts/bitwarden/pull.mjs")).href
);

let found;
try {
  const token = readToken(tokenFile(process.env.GN_BWS_AGENT || "infra-mini"));
  found = listed("secret", token).filter((secret) => secret.key === NAME);
} catch (error) {
  fail(error.message);
}
if (found.length !== 1) fail(`expected one secret named ${NAME}, found ${found.length}`);

const run = spawnSync(signer, ["sign", version, ...files], {
  input: found[0].value,
  stdio: ["pipe", "inherit", "inherit"],
});
process.exit(run.status ?? 1);
